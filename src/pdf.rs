//! PDF page rendering via pdfium (the library backing Chrome's PDF viewer).
//!
//! The pdfium shared library is bound dynamically at runtime; see README.md for
//! how to obtain it on each platform.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use pdfium_render::prelude::*;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

thread_local! {
    // Bind to pdfium lazily and keep it for the lifetime of the UI thread: binding
    // re-loads the shared library, which we don't want to repeat on every page turn.
    static PDFIUM: RefCell<Option<Pdfium>> = const { RefCell::new(None) };
}

fn with_pdfium<R>(f: impl FnOnce(&Pdfium) -> Result<R>) -> Result<R> {
    PDFIUM.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let bindings = Pdfium::bind_to_library(pdfium_library_path())
                .or_else(|_| Pdfium::bind_to_system_library())
                .map_err(|e| anyhow!("failed to load the pdfium library: {e}"))?;
            *slot = Some(Pdfium::new(bindings));
        }
        f(slot.as_ref().expect("pdfium just initialized"))
    })
}

/// Path of the pdfium shared library. Everywhere except iOS this is in the
/// current directory (the loader also falls back to the system library); on iOS
/// it's the binary of `pdfium.framework` in the app bundle's `Frameworks/` dir,
/// since a sandboxed app can only load code that's embedded (and code-signed) in
/// its bundle, and the App Store only accepts libraries wrapped in a framework.
fn pdfium_library_path() -> PathBuf {
    #[cfg(target_os = "ios")]
    {
        // `<App>.app/tunecall` -> `<App>.app/Frameworks/pdfium.framework/pdfium`,
        // made by the build's "Embed pdfium framework" phase.
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            return dir.join("Frameworks/pdfium.framework/pdfium");
        }
    }
    Pdfium::pdfium_platform_library_name_at_path("./")
}

/// Number of pages in the document at `path`.
pub fn page_count(path: &str) -> Result<u16> {
    with_pdfium(|pdfium| {
        let doc = pdfium.load_pdf_from_file(path, None)?;
        Ok(doc.pages().len())
    })
}

/// Copy `count` consecutive pages starting at 0-based `first` from `src` into a
/// fresh PDF written to `dest`. Preserves the original page bytes (no
/// re-rasterization), so the output is small and stays sharp. Clamps `count` to
/// the pages actually available so a "share 2 pages" on the last page still
/// produces a 1-page file rather than an error.
pub fn export_pages(src: &str, first: u16, count: u16, dest: &Path) -> Result<()> {
    with_pdfium(|pdfium| {
        let source = pdfium.load_pdf_from_file(src, None)?;
        let total = source.pages().len();
        if first >= total {
            return Err(anyhow!(
                "first page {first} is out of range (document has {total} pages)"
            ));
        }
        // At least one page — a 0-count request would produce an empty PDF
        // that most readers reject as malformed.
        let want = count.max(1);
        let available = total - first;
        let take = want.min(available);
        let last = first + take - 1;

        let mut out = pdfium.create_new_pdf()?;
        out.pages_mut()
            .copy_page_range_from_document(&source, first..=last, 0)?;
        out.save_to_file(dest)?;
        Ok(())
    })
}

/// Render the 0-based `index` page of `path`, scaled to `target_width` pixels
/// wide. With `invert`, the RGB channels are flipped pixel-wise so a black-on-
/// white sheet renders white-on-black (a "dark mode" for the viewer).
pub fn render_page(path: &str, index: u16, target_width: i32, invert: bool) -> Result<Image> {
    with_pdfium(|pdfium| {
        let doc = pdfium.load_pdf_from_file(path, None)?;
        let page = doc.pages().get(index)?;
        let config = PdfRenderConfig::new().set_target_width(target_width.max(1));
        let bitmap = page.render_with_config(&config)?;

        let width = bitmap.width() as u32;
        let height = bitmap.height() as u32;
        let mut rgba = bitmap.as_rgba_bytes();
        if invert {
            for px in rgba.as_chunks_mut::<4>().0 {
                px[0] = 255 - px[0];
                px[1] = 255 - px[1];
                px[2] = 255 - px[2];
            }
        }
        let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, width, height);
        Ok(Image::from_rgba8(buffer))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs the pdfium library in the current directory (`./fetch-pdfium.sh linux`),
    /// so it only runs with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn renders_and_exports_pages() {
        let base = std::env::temp_dir().join(format!("tunecall-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let src = base.join("src.pdf");
        let dest = base.join("dest.pdf");

        // A 3-page PDF with a black square on each page.
        with_pdfium(|pdfium| {
            let mut doc = pdfium.create_new_pdf()?;
            for _ in 0..3 {
                let mut page = doc.pages_mut().create_page_at_end(PdfPagePaperSize::a4())?;
                page.objects_mut().create_path_object_rect(
                    PdfRect::new_from_values(100.0, 100.0, 400.0, 400.0),
                    None,
                    None,
                    Some(PdfColor::BLACK),
                )?;
            }
            doc.save_to_file(&src)?;
            Ok(())
        })
        .unwrap();
        let src = src.to_str().unwrap();
        assert_eq!(page_count(src).unwrap(), 3);

        let image = render_page(src, 1, 200, false).unwrap();
        let pixels = image.to_rgba8().unwrap();
        assert_eq!(pixels.width(), 200);
        assert!(pixels.as_slice().iter().any(|p| p.r == 0));
        assert!(pixels.as_slice().iter().any(|p| p.r == 255));

        export_pages(src, 2, 2, &dest).unwrap();
        assert_eq!(page_count(dest.to_str().unwrap()).unwrap(), 1);

        std::fs::remove_dir_all(&base).ok();
    }
}
