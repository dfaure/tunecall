//! App-specific filesystem locations.
//!
//! On desktop the base directory comes from `dirs::data_dir()`; on Android it
//! is set from `android_main` via [`set_data_dir`] using the app-specific path
//! handed to us by the Android runtime.

use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static CHOSEN_PDF_DIR: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Override the base data directory. Called once from `android_main`. A no-op
/// if the directory was already resolved.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn set_data_dir(dir: PathBuf) {
    let _ = DATA_DIR.set(dir);
}

/// Base directory for all app data (DB + PDFs).
pub fn data_dir() -> PathBuf {
    DATA_DIR.get_or_init(default_data_dir).clone()
}

#[cfg(not(target_os = "android"))]
fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tunecall")
}

#[cfg(target_os = "android")]
fn default_data_dir() -> PathBuf {
    // Unreachable in practice: android_main resolves the app-specific path and
    // calls set_data_dir() before anything reads it. There is no usable
    // hardcoded fallback on modern Android — scoped storage blocks arbitrary
    // shared paths like /storage/emulated/0/Download.
    panic!("data dir not initialized; android_main must call set_data_dir() first");
}

/// Directory holding the `.pdf` books (and, on desktop, any locally authored
/// `.db` indexes).
///
/// On iOS this is the app's user-visible `Documents/` folder, exposed to the
/// Files app and Finder (via `UIFileSharingEnabled` /
/// `LSSupportsOpeningDocumentsInPlace` in the Info.plist) so users can drop
/// their own books in. Everywhere else it's a `pdfs/` subfolder of the (hidden)
/// data dir. Downloaded `.db` indexes always land in [`download_dir`], never
/// here, so on iOS the exposed folder stays PDF-only.
#[cfg(target_os = "ios")]
pub fn pdf_dir() -> PathBuf {
    documents_dir()
}

#[cfg(not(target_os = "ios"))]
pub fn pdf_dir() -> PathBuf {
    data_dir().join("pdfs")
}

/// Every directory to look for books in, most preferred first: [`pdf_dir`], then
/// the folder the user chose, if any. The app only ever writes to [`pdf_dir`].
pub fn pdf_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![pdf_dir()];
    dirs.extend(chosen_pdf_dir());
    dirs
}

/// The directory to tell the user to put PDFs in: the folder they chose (even if
/// it's currently missing, e.g. on an unplugged drive), else [`pdf_dir`].
pub fn user_pdf_dir() -> PathBuf {
    chosen_pdf_dir().unwrap_or_else(pdf_dir)
}

/// Set the folder the user chose for their PDFs (`None` for none). Called
/// at startup with the saved setting, and when the user picks another one.
pub fn set_chosen_pdf_dir(dir: Option<PathBuf>) {
    *CHOSEN_PDF_DIR.write().unwrap() = dir;
}

fn chosen_pdf_dir() -> Option<PathBuf> {
    CHOSEN_PDF_DIR.read().unwrap().clone()
}

/// The app's `Documents/` directory on iOS: the user-visible, file-sharing-
/// exposed folder where books are dropped. Resolved via `dirs`, falling back to
/// `$HOME/Documents` (the sandbox home) if the platform lookup returns nothing.
#[cfg(target_os = "ios")]
fn documents_dir() -> PathBuf {
    dirs::document_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Documents")))
        .unwrap_or_else(|| PathBuf::from("Documents"))
}

/// Directory where Reload writes the indexes it downloads from the server.
/// Kept separate from [`pdf_dir`] so a download never clobbers locally authored
/// indexes — the viewer reads [`pdf_dirs`] first, then this. Always under the
/// hidden data dir, so downloaded indexes never clutter the iOS `Documents/`
/// folder the user sees.
pub fn download_dir() -> PathBuf {
    data_dir().join("downloaded")
}

/// File holding the user's setlists (JSON). The app's only writable user data;
/// lives in the data-dir root, beside the `pdfs/` and `downloaded/` folders.
pub fn setlists_path() -> PathBuf {
    data_dir().join("setlists.json")
}

/// File holding the user's app settings (JSON). Lives in the data-dir root,
/// beside `setlists.json`.
pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chosen_folder_is_searched_after_the_app_folder() {
        let chosen = PathBuf::from("/nonexistent/Fake Books");
        set_chosen_pdf_dir(Some(chosen.clone()));
        assert_eq!(pdf_dirs(), [pdf_dir(), chosen.clone()]);
        // Shown even though it's missing, so the user sees what is configured.
        assert_eq!(user_pdf_dir(), chosen);
        set_chosen_pdf_dir(None);
    }
}
