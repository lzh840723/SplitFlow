//! Platform screenshot & window-ID helpers.
//!
//! On macOS, the primary screenshot path runs in-process
//! `[WKWebView takeSnapshotWithConfiguration:nil completionHandler:]`, which requires **no**
//! macOS Screen Recording TCC permission, falling back to `/usr/sbin/screencapture -x -o -l <wid>`
//! with a hard 5-second timeout and RAII temporary file cleanup.

/// Standard 8-byte PNG signature (`PNG Specification §5.2`).
pub const PNG_MAGIC_HEADER: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Verify whether `bytes` starts with the 8-byte PNG Magic Header.
pub fn is_valid_png(bytes: &[u8]) -> bool {
    bytes.len() >= PNG_MAGIC_HEADER.len() && &bytes[..PNG_MAGIC_HEADER.len()] == PNG_MAGIC_HEADER
}

/// Safely convert a signed `NSInteger` (`isize`) from `NSWindow::windowNumber` into a positive
/// `CGWindowID` (`u32`), returning `None` on non-positive or out-of-range values.
pub fn window_number_to_cg_window_id(window_number: isize) -> Option<u32> {
    u32::try_from(window_number).ok().filter(|&id| id > 0)
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage, NSWindow};
    use objc2_foundation::{NSDictionary, NSError};
    use objc2_web_kit::WKWebView;

    use super::{is_valid_png, window_number_to_cg_window_id};

    const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(6);
    const SCREENCAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
    const WINDOW_ID_TIMEOUT: Duration = Duration::from_secs(2);
    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempFileGuard {
        path: PathBuf,
    }

    impl TempFileGuard {
        fn new() -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir()
                .join(format!("splitflow-tauri-qa-cap-{pid}-{seq}.png"));
            Self { path }
        }
    }

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Resolve the macOS `CGWindowID` (`NSWindow::windowNumber`) safely on the main thread.
    pub fn cg_window_id<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) -> Option<u32> {
        let (tx, rx) = mpsc::sync_channel::<Option<u32>>(1);
        let dispatch_res = window.with_webview(move |wv| {
            let ptr = wv.ns_window().cast::<NSWindow>();
            let wid = if ptr.is_null() {
                None
            } else {
                // SAFETY: `wv.ns_window()` is valid on the main thread for the duration of
                // `with_webview`, and we checked non-null before dereferencing.
                let ns_window = unsafe { &*ptr };
                window_number_to_cg_window_id(ns_window.windowNumber())
            };
            let _ = tx.send(wid);
        });
        if dispatch_res.is_err() {
            return None;
        }
        rx.recv_timeout(WINDOW_ID_TIMEOUT).ok().flatten()
    }

    /// Capture a PNG screenshot of `window` via in-process `WKWebView::takeSnapshotWithConfiguration`
    /// (TCC-free), falling back to `/usr/sbin/screencapture -x -o -l <cg_window_id>`.
    pub fn capture_window_png<R: tauri::Runtime>(
        window: &tauri::WebviewWindow<R>,
    ) -> Result<Vec<u8>, String> {
        let primary_err = match capture_via_wkwebview_snapshot(window) {
            Ok(bytes) => return Ok(bytes),
            Err(err) => err,
        };

        if let Some(wid) = cg_window_id(window) {
            match capture_via_screencapture_fallback(wid) {
                Ok(bytes) => return Ok(bytes),
                Err(fallback_err) => {
                    return Err(format!(
                        "WKWebView takeSnapshot failed ({primary_err}); screencapture fallback failed ({fallback_err})"
                    ));
                }
            }
        }

        Err(format!(
            "WKWebView takeSnapshot failed ({primary_err}); no valid CGWindowID available for screencapture fallback"
        ))
    }

    fn capture_via_wkwebview_snapshot<R: tauri::Runtime>(
        window: &tauri::WebviewWindow<R>,
    ) -> Result<Vec<u8>, String> {
        let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(1);
        let shared_tx = Arc::new(Mutex::new(Some(tx)));
        let dispatch_tx = Arc::clone(&shared_tx);

        let dispatch_res = window.with_webview(move |wv| {
            let ptr = wv.inner().cast::<WKWebView>();
            if ptr.is_null() {
                if let Ok(mut guard) = dispatch_tx.lock() {
                    if let Some(sender) = guard.take() {
                        let _ = sender.send(Err("WKWebView pointer was null".into()));
                    }
                }
                return;
            }

            let cb_tx = Arc::clone(&dispatch_tx);
            let completion = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
                let result: Result<Vec<u8>, String> = (|| {
                    if !error.is_null() {
                        // SAFETY: Non-null NSError provided by WebKit for the lifetime of this
                        // completion handler; never stored or escaped beyond this block.
                        let err_ref = unsafe { &*error };
                        return Err(format!(
                            "WKWebView takeSnapshot error: {}",
                            err_ref.localizedDescription()
                        ));
                    }
                    if image.is_null() {
                        return Err("WKWebView takeSnapshot returned null NSImage".into());
                    }
                    // SAFETY: Non-null NSImage provided by WebKit for the lifetime of this
                    // completion handler; immediately converted into owned PNG Vec<u8>.
                    let img_ref = unsafe { &*image };
                    let tiff_data = img_ref
                        .TIFFRepresentation()
                        .ok_or_else(|| "NSImage::TIFFRepresentation returned None".to_string())?;
                    let bitmap = NSBitmapImageRep::imageRepWithData(&tiff_data).ok_or_else(
                        || "NSBitmapImageRep::imageRepWithData returned None".to_string(),
                    )?;
                    let empty_props = NSDictionary::new();
                    // SAFETY: `empty_props` is an empty NSDictionary matching the expected key/value types.
                    let png_data = unsafe {
                        bitmap.representationUsingType_properties(
                            NSBitmapImageFileType::PNG,
                            &empty_props,
                        )
                    }
                    .ok_or_else(|| "NSBitmapImageRep PNG encoding returned None".to_string())?;
                    let bytes = png_data.to_vec();
                    if !is_valid_png(&bytes) {
                        return Err(format!(
                            "WKWebView snapshot bytes ({} bytes) did not have a valid PNG header",
                            bytes.len()
                        ));
                    }
                    Ok(bytes)
                })();

                if let Ok(mut guard) = cb_tx.lock() {
                    if let Some(sender) = guard.take() {
                        let _ = sender.send(result);
                    }
                }
            });

            // SAFETY: `wv.inner()` is a live `WKWebView` on the main thread inside `with_webview`,
            // and `completion` is an `RcBlock` valid across the async Objective-C callback.
            let wk_webview = unsafe { &*ptr };
            unsafe {
                wk_webview.takeSnapshotWithConfiguration_completionHandler(None, &completion);
            }
        });

        if let Err(err) = dispatch_res {
            return Err(format!("window.with_webview dispatch failed: {err}"));
        }

        rx.recv_timeout(SNAPSHOT_TIMEOUT)
            .map_err(|_| format!("WKWebView takeSnapshot timed out after {}ms", SNAPSHOT_TIMEOUT.as_millis()))?
    }

    fn capture_via_screencapture_fallback(cg_window_id: u32) -> Result<Vec<u8>, String> {
        let guard = TempFileGuard::new();
        let mut child = Command::new("/usr/sbin/screencapture")
            .args([
                "-x",
                "-o",
                "-l",
                &cg_window_id.to_string(),
                guard.path.to_str().unwrap_or_default(),
            ])
            .spawn()
            .map_err(|err| format!("failed to spawn /usr/sbin/screencapture: {err}"))?;

        let deadline = Instant::now() + SCREENCAPTURE_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "screencapture timed out after {}ms",
                            SCREENCAPTURE_TIMEOUT.as_millis()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("screencapture wait failed: {err}"));
                }
            }
        };

        if !status.success() {
            return Err(format!("screencapture exited with {status}"));
        }

        let bytes = std::fs::read(&guard.path)
            .map_err(|err| format!("failed to read screencapture output: {err}"))?;
        if !is_valid_png(&bytes) {
            return Err(format!(
                "screencapture output ({} bytes) was not a valid PNG",
                bytes.len()
            ));
        }
        Ok(bytes)
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn cg_window_id<R: tauri::Runtime>(_window: &tauri::WebviewWindow<R>) -> Option<u32> {
        None
    }

    pub fn capture_window_png<R: tauri::Runtime>(
        _window: &tauri::WebviewWindow<R>,
    ) -> Result<Vec<u8>, String> {
        Err("native screenshot capture not yet implemented on this OS".into())
    }
}

pub use imp::{capture_window_png, cg_window_id};
