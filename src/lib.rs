// Prevent console window in addition to Slint window in Windows release builds when, e.g., starting the app via file manager. Ignored on other platforms.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::collections::HashMap;
use std::error::Error;
use std::rc::Rc;

use slint::{Image, VecModel};

mod annotations;
mod db;
#[cfg(target_os = "android")]
mod immersive;
mod import;
mod pdf;
mod setlist;
mod settings;
mod share;
mod storage;
mod sync;

use db::Song;

// Include the slint-generated code
slint::include_modules!();

/// Width, in pixels, that PDF pages are rasterized to. The UI scales the result
/// to fit, so this is really a quality/sharpness knob.
const RENDER_WIDTH: i32 = 1200;

/// Cap on the rasterization upscale for pinch-zoom re-renders. Beyond ~2x the
/// bitmap of a tall page would exceed common GPU texture size limits (4096px)
/// and the pixel buffer gets very large.
const MAX_RENDER_ZOOM: f32 = 2.0;

/// Max search results shown at once.
const SEARCH_LIMIT: usize = 300;

/// Tab indices (must match the `Tab` order in `app-window.slint`).
const TAB_SEARCH: i32 = 0;
const TAB_BOOKS: i32 = 2;

/// What's currently shown in the viewer.
struct ViewerState {
    path: String,
    page: u16,
    count: u16,
    /// Index into the current nav list, so Prev/Next result can find the
    /// neighboring song.
    result_idx: usize,
    /// Width the page is currently rasterized at (bumped by pinch-zoom
    /// re-renders, reset to `RENDER_WIDTH` on every page change).
    render_width: i32,
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) -> Result<(), Box<dyn Error>> {
    // Resolve the app-specific storage directory before anything touches it.
    // There is no usable fallback on modern Android (scoped storage blocks
    // arbitrary shared paths), so a missing path is fatal.
    let data_dir = app
        .external_data_path()
        .or_else(|| app.internal_data_path())
        .expect("Android provided no app data path");
    storage::set_data_dir(data_dir);

    // File logging is opt-in (Books tab toggle): off by default so we don't
    // write a debug log for every user. The logger can't be reconfigured after
    // start(), so the choice is read once here and a toggle change only takes
    // effect on the next launch. When disabled we install no logger, so the
    // log:: calls below simply no-op.
    if settings::load().file_logging {
        // Log to a file inside the app data dir (shared storage like Download/
        // is not writable on modern Android without extra permissions).
        flexi_logger::Logger::try_with_env_or_str(
            "debug,android_activity::activity_impl::glue=off",
        )?
        .log_to_file(
            flexi_logger::FileSpec::default()
                .directory(storage::data_dir())
                .basename("tunecall"),
        )
        .format(flexi_logger::detailed_format)
        .start()?;
    }

    log::info!("tunecall started");
    // Stash the app handle for the immersive-fullscreen JNI calls (the viewer
    // hides the system bars). Clone: slint::android::init consumes `app`.
    immersive::init(app.clone());
    slint::android::init(app).unwrap();
    log::debug!("slint::android initialized");
    let ret = tunecall_main();
    if let Err(ref e) = ret {
        log::error!("{:?}", e);
    }
    // When we get here, exit process so Android restarts fresh next time
    std::process::exit(0);
}

/// (Re)load all per-PDF indexes into `library` and update the idle status.
fn reload_library(ui: &AppWindow, library: &Rc<RefCell<Vec<Song>>>) {
    match db::load_library() {
        Ok(songs) => {
            log::info!("loaded {} songs from per-PDF indexes", songs.len());
            *library.borrow_mut() = songs;
        }
        Err(e) => {
            log::warn!("loading library failed: {e}");
            library.borrow_mut().clear();
        }
    }
    set_idle_status(ui, library);
}

/// Status line shown when no search is active.
fn set_idle_status(ui: &AppWindow, library: &Rc<RefCell<Vec<Song>>>) {
    ui.set_status_error(false);
    let n = library.borrow().len();
    if n > 0 {
        let note = unmatched_note();
        ui.set_status(format!("{n} songs indexed. Type to search.{note}").into());
    } else if db::list_books().is_empty() {
        // The Books tab always shows the install path, so the status line just
        // needs to point the user at Reload.
        ui.set_status("No song indexes found. Tap Reload to download them.".into());
    } else {
        // Indexes are present but no PDF matches one, either because none is
        // installed or because it isn't named after its book.
        ui.set_status("No matching PDFs yet: see the Books tab.".into());
    }
}

/// " N PDFs don't match any book." when some PDFs are wrongly named, else "".
fn unmatched_note() -> String {
    match db::unmatched_pdf_count() {
        0 => String::new(),
        1 => " 1 PDF doesn't match any book.".to_string(),
        u => format!(" {u} PDFs don't match any book."),
    }
}

/// Ask for the folder holding the user's PDFs, then remember it and rescan.
/// Cancelling the dialog changes nothing.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn choose_pdf_folder(ui_handle: slint::Weak<AppWindow>) {
    let result = slint::spawn_local(async move {
        let Some(ui) = ui_handle.upgrade() else {
            return;
        };
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title("Choose the folder with your PDFs")
            .set_parent(&ui.window().window_handle());
        let current = storage::user_pdf_dir();
        if current.is_dir() {
            dialog = dialog.set_directory(current);
        }
        let Some(folder) = dialog.pick_folder().await else {
            return;
        };
        let folder = folder.path().to_path_buf();
        log::info!("PDF folder set to {}", folder.display());

        storage::set_chosen_pdf_dir(Some(folder.clone()));
        ui.set_pdf_dir(folder.display().to_string().into());
        ui.invoke_refresh_installed();

        let mut s = settings::load();
        s.pdf_folder = Some(folder);
        if let Err(e) = settings::save(&s) {
            log::warn!("saving settings failed: {e}");
            // Set last, so the rescan's idle status doesn't overwrite it.
            ui.set_status_error(true);
            ui.set_status(format!("Could not remember the folder: {e}").into());
        }
    });
    if let Err(e) = result {
        log::error!("failed to open the folder dialog: {e}");
    }
}

/// iOS only: leave a `README.txt` in the (empty) Documents folder so it shows up
/// in the Files app and tells the user what to put there. Skipped once any PDF
/// is present, and never overwrites an existing README. Failures are logged only.
#[cfg(target_os = "ios")]
fn ensure_pdf_dir_readme(pdf_dir: &std::path::Path) {
    let has_pdf = std::fs::read_dir(pdf_dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            e.path()
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("pdf"))
        });
    if has_pdf {
        return;
    }
    let readme = pdf_dir.join("README.txt");
    if !readme.exists()
        && let Err(e) = std::fs::write(
            &readme,
            "Put your fake-book PDFs in this folder, each named after the code \
             shown under its book's title in TuneCall's Books tab (e.g. \
             realbk1h.pdf). Then open TuneCall and tap Reload.\n",
        )
    {
        log::warn!("could not write {}: {e}", readme.display());
    }
}

/// Best-effort read of recent own-process log lines from the Android crash
/// buffer. Since API 16 an app can `logcat` its own process without any
/// permission, and the crash buffer persists native aborts / uncaught JVM
/// exceptions across restarts — the one place a viewer-side bug that killed
/// the process might still be visible. Empty string when nothing is available
/// (also on desktop), so the caller can hide the Copy button.
fn read_logcat_crash_section() -> String {
    #[cfg(target_os = "android")]
    {
        let Ok(out) = std::process::Command::new("logcat")
            .args(["-d", "-b", "crash", "-t", "200"])
            .output()
        else {
            return String::new();
        };
        if !out.status.success() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if text.trim().is_empty() {
            String::new()
        } else {
            format!("=== logcat crash buffer (last 200 lines) ===\n{text}")
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        String::new()
    }
}

/// Read the tail (last `max_bytes`) of the most recent `.log` file in
/// `data_dir()` for the "View log" menu item, with a small header naming the
/// source path (so the user can find it over USB) and a friendly status when
/// the log doesn't exist yet.
fn read_file_log_section(max_bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};

    let dir = storage::data_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) => return format!("Cannot read {}: {e}", dir.display()),
    };
    let latest = entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".log")
        })
        .filter_map(|e| {
            let modified = e.metadata().and_then(|m| m.modified()).ok()?;
            Some((modified, e.path()))
        })
        .max_by_key(|(m, _)| *m)
        .map(|(_, p)| p);
    let Some(path) = latest else {
        return "No file log yet. Turn on Debug logging in the menu, restart \
                the app, then reproduce — the log will show up here."
            .to_string();
    };
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) => return format!("Cannot open {}: {e}", path.display()),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    // Seek to a byte-boundary that yields at most `max_bytes` of tail.
    let start = len.saturating_sub(max_bytes);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return format!("Cannot seek in {}", path.display());
    }
    let mut buf = Vec::with_capacity(max_bytes as usize);
    if let Err(e) = file.read_to_end(&mut buf) {
        return format!("Cannot read {}: {e}", path.display());
    }
    // Truncate any leading partial line so the first shown row is complete.
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if start > 0
        && let Some(nl) = text.find('\n')
    {
        text.drain(..=nl);
    }
    format!(
        "=== file log ({}, last {} KiB) ===\n{}\n[{}]",
        path.display(),
        max_bytes / 1024,
        text,
        path.display()
    )
}

fn book_stem_from_path(path: &str) -> String {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

fn load_and_set_annotations(ui: &AppWindow, state: &ViewerState) {
    let stem = book_stem_from_path(&state.path);
    let all = annotations::load(&stem, state.page);
    // Split by kind into two Slint models so the overlay's two `for` loops each
    // render the shape they know how to draw, without conditionals per row.
    let mut texts: Vec<AnnotationItem> = Vec::new();
    let mut rects: Vec<RectangleItem> = Vec::new();
    for a in all {
        match a.kind {
            annotations::AnnotationKind::Text => texts.push(AnnotationItem {
                id: a.id as i32,
                x: a.x,
                y: a.y,
                text: a.text.into(),
            }),
            annotations::AnnotationKind::Rect => rects.push(RectangleItem {
                id: a.id as i32,
                x: a.x,
                y: a.y,
                w: a.w,
                h: a.h,
            }),
        }
    }
    ui.set_page_annotations(Rc::new(VecModel::from(texts)).into());
    ui.set_page_rectangles(Rc::new(VecModel::from(rects)).into());
}

/// Sanitized filename base for the shared PDF. Strips filesystem-hostile
/// characters (Windows/Android reject `\/:*?"<>|` and control chars in file
/// names), trims wrapping whitespace and dots, and caps the length so a
/// pathological title can't produce a filename longer than most filesystems
/// accept. Falls back to `"shared"` when there's nothing usable left.
fn sanitize_filename(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    let out: String = trimmed.chars().take(100).collect();
    if out.is_empty() {
        "shared".to_string()
    } else {
        out
    }
}

/// Where the exporter writes a PDF to be handed to the share sheet.
/// Android: the app-private `getFilesDir()/share`, matching the FileProvider
/// entry in `res/xml/filepaths.xml` (any other path would fail to resolve to
/// a content:// URI). Elsewhere: the OS temp dir — no share sheet exists on
/// desktop, but writing the file makes the export path testable.
fn share_dir() -> std::path::PathBuf {
    #[cfg(target_os = "android")]
    {
        if let Some(app) = crate::immersive::app()
            && let Some(p) = app.internal_data_path()
        {
            return p.join("share");
        }
    }
    std::env::temp_dir().join("tunecall").join("share")
}

/// Render the page described by `state` into the viewer, at the width it was
/// last rasterized at — so flipping pages while zoomed in (e.g. to crop the
/// margins) keeps both the zoom and its sharpness. The inverted-colors setting
/// is read from the UI so any toggle from the menu is picked up automatically.
fn show_page(ui: &AppWindow, state: &ViewerState) {
    ui.set_viewer_error("".into());
    ui.set_page_number(state.page as i32 + 1);
    ui.set_page_count(state.count as i32);
    // Number of pages left from here (inclusive), so the share dialog's spinbox
    // can't offer to grab more than the PDF has.
    ui.set_share_max_pages(state.count.saturating_sub(state.page).max(1) as i32);
    load_and_set_annotations(ui, state);
    let inverted = ui.get_viewer_inverted();
    match pdf::render_page(&state.path, state.page, state.render_width, inverted) {
        Ok(img) => ui.set_page_image(img),
        Err(e) => {
            log::warn!("render_page failed: {e}");
            ui.set_page_image(Image::default());
            ui.set_viewer_error(format!("Cannot render PDF: {e}").into());
        }
    }
}

fn empty_results() -> slint::ModelRc<SongResult> {
    Rc::new(VecModel::<SongResult>::default()).into()
}

/// Empty the Search tab's results and its result count.
fn clear_search(ui: &AppWindow, results: &Rc<RefCell<Vec<Song>>>) {
    results.borrow_mut().clear();
    ui.set_results(empty_results());
    ui.set_search_status("".into());
}

/// Populate the Books overlay list (every indexed book + whether its PDF is
/// installed). Re-run after Reload so its effect shows there.
fn refresh_books(ui: &AppWindow) {
    let items: Vec<BookEntry> = db::list_books()
        .into_iter()
        .map(|b| BookEntry {
            name: b.name.into(),
            title: b.title.unwrap_or_default().into(),
            installed: b.has_pdf,
        })
        .collect();
    ui.set_book_list(Rc::new(VecModel::from(items)).into());
}

/// (Re)build the book stem → friendly title map from the indexed books, so the
/// UI can show "557 Standards" instead of the cryptic "557standrd" stem.
fn refresh_book_titles(titles: &Rc<RefCell<HashMap<String, String>>>) {
    let mut map = HashMap::new();
    for b in db::list_books() {
        if let Some(t) = b.title {
            map.insert(b.name.to_lowercase(), t);
        }
    }
    *titles.borrow_mut() = map;
}

/// Friendly book name for `stem`, falling back to the file stem when the index
/// recorded no title.
fn book_label(titles: &HashMap<String, String>, stem: &str) -> String {
    titles
        .get(&stem.to_lowercase())
        .cloned()
        .unwrap_or_else(|| stem.to_string())
}

/// "Book Title · p.N" for a song row, using the friendly title where known (the
/// file stem otherwise). N is the 1-based render page the viewer shows.
fn book_subtitle(titles: &HashMap<String, String>, stem: &str, page: i32) -> String {
    format!("{} · p.{}", book_label(titles, stem), page + 1)
}

/// Push the setlist list (name + song count) to the Setlists tab.
fn refresh_setlists(ui: &AppWindow, setlists: &Rc<RefCell<Vec<setlist::Setlist>>>) {
    let items: Vec<SetlistEntry> = setlists
        .borrow()
        .iter()
        .map(|s| SetlistEntry {
            name: s.name.clone().into(),
            song_count: s.songs.len() as i32,
        })
        .collect();
    ui.set_setlists(Rc::new(VecModel::from(items)).into());
}

/// Reflect the currently edited setlist (if any) into the editor properties.
/// `editing == None` collapses the editor back to the setlist list view
/// (`editing-index = -1`). Each song's `available` flag is whether its PDF is
/// installed (else it shows greyed and opens to a render error).
fn refresh_editor(
    ui: &AppWindow,
    setlists: &Rc<RefCell<Vec<setlist::Setlist>>>,
    editing: &Rc<RefCell<Option<usize>>>,
    titles: &Rc<RefCell<HashMap<String, String>>>,
) {
    let lists = setlists.borrow();
    let current = (*editing.borrow()).and_then(|i| lists.get(i).map(|sl| (i, sl)));
    if let Some((i, sl)) = current {
        let titles = titles.borrow();
        ui.set_editing_index(i as i32);
        ui.set_editing_name(sl.name.clone().into());
        let songs: Vec<SetlistSongEntry> = sl
            .songs
            .iter()
            .map(|s| SetlistSongEntry {
                title: s.title.clone().into(),
                subtitle: book_subtitle(&titles, &s.book, s.page).into(),
                available: db::resolve_pdf(&s.book).is_some(),
            })
            .collect();
        ui.set_editing_songs(Rc::new(VecModel::from(songs)).into());
    } else {
        ui.set_editing_index(-1);
        ui.set_editing_name("".into());
        ui.set_editing_songs(Rc::new(VecModel::<SetlistSongEntry>::default()).into());
    }
}

/// Persist setlists, logging (but not surfacing) failures — a failed save must
/// not block the edit the user just made.
fn save_setlists(setlists: &Rc<RefCell<Vec<setlist::Setlist>>>) {
    if let Err(e) = setlist::save(&setlists.borrow()) {
        log::warn!("saving setlists failed: {e}");
    }
}

/// Open the song at `idx` of the current nav list in the viewer. The nav list is
/// whatever the viewer is stepping through — the search hits or a setlist's
/// songs. Opening from a list and stepping Prev/Next both funnel through here.
fn open_result_at(
    ui: &AppWindow,
    nav: &Rc<RefCell<Vec<Song>>>,
    viewer: &Rc<RefCell<Option<ViewerState>>>,
    titles: &Rc<RefCell<HashMap<String, String>>>,
    idx: usize,
) {
    let (song, total) = {
        let nav = nav.borrow();
        let Some(song) = nav.get(idx).cloned() else {
            return;
        };
        (song, nav.len())
    };
    let path = song.file.to_string_lossy().into_owned();
    log::info!(
        "opening '{}' -> {} page {} ({path})",
        song.title,
        song.book,
        song.page
    );
    let count = pdf::page_count(&path).unwrap_or(0);
    let page = song.page.clamp(0, count.saturating_sub(1) as i32) as u16;

    // Show only the book's friendly name: the song title is in the page itself,
    // and would be wrong once the user pages Prev/Next to another song.
    ui.set_viewer_title(book_label(&titles.borrow(), &song.book).into());
    ui.set_result_index(idx as i32);
    ui.set_result_count(total as i32);
    // A different song starts back at fit-to-window zoom (page flips within a
    // song keep the zoom; see show_page).
    ui.set_viewer_zoom(1.0);
    ui.set_viewer_pan_x(0.0);
    ui.set_viewer_pan_y(0.0);
    let state = ViewerState {
        path,
        page,
        count,
        result_idx: idx,
        render_width: RENDER_WIDTH,
    };
    show_page(ui, &state);
    *viewer.borrow_mut() = Some(state);
    // A freshly opened song hasn't been added to the setlist yet; reset the
    // viewer's Add confirmation (only meaningful while in add mode).
    ui.set_viewer_added(false);
    ui.set_viewer_visible(true);
}

/// Append `song` to the setlist currently being edited and refresh the UI.
/// Shared by the list's Add button and the viewer's Add button.
fn add_song_to_editing(
    ui: &AppWindow,
    setlists: &Rc<RefCell<Vec<setlist::Setlist>>>,
    editing: &Rc<RefCell<Option<usize>>>,
    titles: &Rc<RefCell<HashMap<String, String>>>,
    song: Song,
) {
    let Some(i) = *editing.borrow() else {
        return;
    };
    if let Some(sl) = setlists.borrow_mut().get_mut(i) {
        sl.songs.push(setlist::SetlistSong {
            title: song.title,
            book: song.book,
            page: song.page,
        });
    }
    save_setlists(setlists);
    refresh_editor(ui, setlists, editing, titles);
    refresh_setlists(ui, setlists);
}

pub fn tunecall_main() -> Result<(), Box<dyn Error>> {
    std::panic::set_hook(Box::new(|info| {
        log::error!("Panic occurred: {}", info);
    }));

    let ui = AppWindow::new()?;

    // Create the PDF folder on first run so users have somewhere to drop books
    // (and the indexes that Reload downloads).
    let pdf_dir = storage::pdf_dir();
    if let Err(e) = std::fs::create_dir_all(&pdf_dir) {
        log::warn!("could not create {}: {e}", pdf_dir.display());
    }
    // iOS: the books folder is the app's Documents dir, exposed to the Files app.
    // Drop a note in it so it shows up (an empty app folder may not appear) and
    // explains what it's for. No-op elsewhere.
    #[cfg(target_os = "ios")]
    ensure_pdf_dir_readme(&pdf_dir);

    // The whole library, and the current search results (clones, so a clicked
    // row maps straight back to its song).
    let library: Rc<RefCell<Vec<Song>>> = Rc::new(RefCell::new(Vec::new()));
    let results: Rc<RefCell<Vec<Song>>> = Rc::new(RefCell::new(Vec::new()));
    let viewer: Rc<RefCell<Option<ViewerState>>> = Rc::new(RefCell::new(None));

    // The list the viewer is currently stepping through (search hits or a
    // setlist's songs). Kept separate from `results` so the Search tab's
    // displayed list and the viewer's Prev/Next can't desync.
    let nav: Rc<RefCell<Vec<Song>>> = Rc::new(RefCell::new(Vec::new()));

    // Setlists: the app's only writable user data, loaded from disk. `editing`
    // is the index of the setlist open in the editor (None = list view);
    // `add_hits` backs the in-editor "add songs" search.
    let setlists: Rc<RefCell<Vec<setlist::Setlist>>> = Rc::new(RefCell::new(setlist::load()));
    let editing: Rc<RefCell<Option<usize>>> = Rc::new(RefCell::new(None));
    let add_hits: Rc<RefCell<Vec<Song>>> = Rc::new(RefCell::new(Vec::new()));

    // Book stem → friendly title (for "557 Standards · p.34" instead of stems).
    let book_titles: Rc<RefCell<HashMap<String, String>>> = Rc::new(RefCell::new(HashMap::new()));

    storage::set_chosen_pdf_dir(settings::load().pdf_folder);
    reload_library(&ui, &library);
    refresh_book_titles(&book_titles);
    refresh_books(&ui);
    refresh_setlists(&ui, &setlists);
    refresh_editor(&ui, &setlists, &editing, &book_titles);
    // Land on the Books tab when nothing is installed yet (fresh setup needs
    // PDFs), otherwise the Search tab.
    ui.set_active_tab(if library.borrow().is_empty() {
        TAB_BOOKS
    } else {
        TAB_SEARCH
    });

    // Folder to drop PDFs into, shown on the Books tab. The instruction wording
    // lives in the UI (so it can be translated) and switches on Slint's built-in
    // `Platform.os` to show the iOS Files-app phrasing vs the USB path.
    ui.set_pdf_dir(storage::user_pdf_dir().display().to_string().into());

    // App name / version / build, for the Books-tab footer (handy in bug reports).
    ui.set_about(
        format!(
            "TuneCall {} ({})",
            env!("CARGO_PKG_VERSION"),
            env!("GIT_HASH")
        )
        .into(),
    );

    // Settings reflected into the UI on startup. The Android logger only reads
    // `file_logging` at startup, so a change there takes effect on the next
    // launch (the UI says so). The viewer-inverted toggle is live: changing it
    // re-renders the page that's open.
    let saved = settings::load();
    ui.set_file_logging(saved.file_logging);
    ui.set_viewer_inverted(saved.viewer_inverted);
    // Folder the log lands in (data-dir root), shown in the "logging on" dialog
    // so the user can find it over USB.
    ui.set_log_dir(storage::data_dir().display().to_string().into());
    ui.on_set_file_logging(|enabled| {
        let mut s = settings::load();
        s.file_logging = enabled;
        if let Err(e) = settings::save(&s) {
            log::warn!("saving settings failed: {e}");
        }
    });
    // Menu > "View log" reads both sections independently so the two Copy
    // buttons can grab just their own chunk. File-log tail is bounded so a
    // long session doesn't wedge the UI trying to render megabytes of text.
    ui.on_read_crash_log(|| read_logcat_crash_section().into());
    ui.on_read_file_log(|| read_file_log_section(128 * 1024).into());
    ui.on_set_viewer_inverted({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move |enabled| {
            let mut s = settings::load();
            s.viewer_inverted = enabled;
            if let Err(e) = settings::save(&s) {
                log::warn!("saving settings failed: {e}");
            }
            // Re-render the current page so the inversion takes effect at once.
            let ui = ui_handle.unwrap();
            if let Some(state) = viewer.borrow().as_ref() {
                show_page(&ui, state);
            }
        }
    });

    // The viewer asks to go fullscreen (hide the system bars) while it's open;
    // Android-only, a no-op elsewhere (the callback stays unconnected).
    #[cfg(target_os = "android")]
    ui.on_set_immersive(immersive::set);

    // "Import from folder…" button (Books tab, Android only): the desktop has
    // no SAF equivalent, so hide the button there.
    ui.set_import_supported(cfg!(target_os = "android"));

    // "Choose folder…" button (Books tab, desktop only): mobile apps can't read
    // arbitrary folders, they import PDFs instead.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        ui.set_choose_folder_supported(true);
        ui.on_choose_folder({
            let ui_handle = ui.as_weak();
            move || choose_pdf_folder(ui_handle.clone())
        });
    }

    // The Share button (viewer toolbar) needs a platform share sheet, which we
    // only bind on Android — hide it elsewhere so the button doesn't dangle.
    ui.set_share_supported(cfg!(target_os = "android"));

    // The refresh-installed callback runs after a SAF import: rescan the
    // library, refresh titles / books / setlists, and land back on a normal
    // idle status. Wired unconditionally so calling it from tests / a future
    // desktop importer is a no-op instead of a panic.
    ui.on_refresh_installed({
        let ui_handle = ui.as_weak();
        let library = library.clone();
        let results = results.clone();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let book_titles = book_titles.clone();
        move || {
            let ui = ui_handle.unwrap();
            clear_search(&ui, &results);
            reload_library(&ui, &library);
            refresh_book_titles(&book_titles);
            refresh_books(&ui);
            refresh_setlists(&ui, &setlists);
            refresh_editor(&ui, &setlists, &editing, &book_titles);
        }
    });

    // Install the JNI import-completion hook (Android). Marshals from the
    // Java copy thread onto the Slint event loop, then refreshes the library and
    // shows the import result. On desktop this whole block is dead code.
    #[cfg(target_os = "android")]
    {
        let ui_weak = ui.as_weak();
        import::set_on_imported(Box::new(move |count| {
            let ui_weak = ui_weak.clone();
            let _ = ui_weak.upgrade_in_event_loop(move |ui| {
                let (msg, error) = match count {
                    -1 => ("Import failed.".to_string(), true),
                    0 => ("No PDFs imported.".to_string(), false),
                    1 => ("Imported 1 PDF.".to_string(), false),
                    n => (format!("Imported {n} PDFs."), false),
                };
                ui.invoke_refresh_installed();
                // After the refresh, which resets the status to the idle one.
                ui.set_status_error(error);
                let note = if error {
                    String::new()
                } else {
                    unmatched_note()
                };
                ui.set_status(format!("{msg}{note}").into());
            });
        }));
    }

    ui.on_import_folder(|| {
        #[cfg(target_os = "android")]
        {
            match immersive::app() {
                Some(app) => import::launch_folder_picker(app),
                None => log::warn!("import: AndroidApp handle not stashed yet"),
            }
        }
    });

    ui.on_search({
        let ui_handle = ui.as_weak();
        let library = library.clone();
        let results = results.clone();
        let book_titles = book_titles.clone();
        move |text| {
            let ui = ui_handle.unwrap();
            let query = text.trim();
            if query.is_empty() {
                clear_search(&ui, &results);
                return;
            }
            let lib = library.borrow();
            let titles = book_titles.borrow();
            let hits = db::search(&lib, query, SEARCH_LIMIT);
            let items: Vec<SongResult> = hits
                .iter()
                .map(|s| SongResult {
                    title: s.title.clone().into(),
                    subtitle: book_subtitle(&titles, &s.book, s.page).into(),
                })
                .collect();
            let n = items.len();
            ui.set_results(Rc::new(VecModel::from(items)).into());
            ui.set_search_status(if n == 0 {
                "No results".into()
            } else {
                format!("{n} result(s)").into()
            });
            *results.borrow_mut() = hits.into_iter().cloned().collect();
        }
    });

    ui.on_open_result({
        let ui_handle = ui.as_weak();
        let results = results.clone();
        let nav = nav.clone();
        let viewer = viewer.clone();
        let book_titles = book_titles.clone();
        move |idx| {
            let ui = ui_handle.unwrap();
            // The viewer navigates the current search hits. No setlist is being
            // built here, so the viewer's Add button stays hidden.
            ui.set_viewer_add_mode(false);
            *nav.borrow_mut() = results.borrow().clone();
            open_result_at(&ui, &nav, &viewer, &book_titles, idx as usize);
        }
    });

    // Tap a book row: open the book in the viewer, with the book's songs
    // (sorted by page) as the nav list — Prev/Next-page flips within the PDF,
    // Prev/Next-result jumps to the previous/next song in that book.
    ui.on_open_book({
        let ui_handle = ui.as_weak();
        let library = library.clone();
        let nav = nav.clone();
        let viewer = viewer.clone();
        let book_titles = book_titles.clone();
        move |idx| {
            let ui = ui_handle.unwrap();
            let books = db::list_books();
            let Some(book) = books.get(idx as usize) else {
                return;
            };
            if !book.has_pdf {
                return;
            }
            let mut songs: Vec<Song> = library
                .borrow()
                .iter()
                .filter(|s| s.book.eq_ignore_ascii_case(&book.name))
                .cloned()
                .collect();
            if songs.is_empty() {
                return;
            }
            songs.sort_by_key(|s| s.page);
            ui.set_viewer_add_mode(false);
            *nav.borrow_mut() = songs;
            open_result_at(&ui, &nav, &viewer, &book_titles, 0);
        }
    });

    ui.on_next_result({
        let ui_handle = ui.as_weak();
        let nav = nav.clone();
        let viewer = viewer.clone();
        let book_titles = book_titles.clone();
        move || {
            let ui = ui_handle.unwrap();
            let next = match viewer.borrow().as_ref() {
                Some(state) if state.result_idx + 1 < nav.borrow().len() => {
                    Some(state.result_idx + 1)
                }
                _ => None,
            };
            if let Some(idx) = next {
                open_result_at(&ui, &nav, &viewer, &book_titles, idx);
            }
        }
    });

    ui.on_prev_result({
        let ui_handle = ui.as_weak();
        let nav = nav.clone();
        let viewer = viewer.clone();
        let book_titles = book_titles.clone();
        move || {
            let ui = ui_handle.unwrap();
            let prev = match viewer.borrow().as_ref() {
                Some(state) if state.result_idx > 0 => Some(state.result_idx - 1),
                _ => None,
            };
            if let Some(idx) = prev {
                open_result_at(&ui, &nav, &viewer, &book_titles, idx);
            }
        }
    });

    ui.on_save_annotation({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move |x, y, text| {
            let ui = ui_handle.unwrap();
            let slot = viewer.borrow();
            let Some(state) = slot.as_ref() else { return };
            let stem = book_stem_from_path(&state.path);
            if let Err(e) = annotations::save_text(&stem, state.page, x, y, &text) {
                log::warn!("saving annotation failed: {e}");
            }
            load_and_set_annotations(&ui, state);
        }
    });

    ui.on_save_rectangle({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move |x, y, w, h| {
            let ui = ui_handle.unwrap();
            let slot = viewer.borrow();
            let Some(state) = slot.as_ref() else { return };
            let stem = book_stem_from_path(&state.path);
            if let Err(e) = annotations::save_rect(&stem, state.page, x, y, w, h) {
                log::warn!("saving rectangle failed: {e}");
            }
            load_and_set_annotations(&ui, state);
        }
    });

    ui.on_move_annotation({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move |id, x, y| {
            let ui = ui_handle.unwrap();
            let slot = viewer.borrow();
            let Some(state) = slot.as_ref() else { return };
            if let Err(e) = annotations::update_position(id as i64, x, y) {
                log::warn!("moving annotation failed: {e}");
            }
            load_and_set_annotations(&ui, state);
        }
    });

    ui.on_delete_annotation({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move |id| {
            let ui = ui_handle.unwrap();
            let slot = viewer.borrow();
            let Some(state) = slot.as_ref() else { return };
            if let Err(e) = annotations::delete(id as i64) {
                log::warn!("deleting annotation failed: {e}");
            }
            load_and_set_annotations(&ui, state);
        }
    });

    // Reload = download the published indexes from the server, then reload from
    // disk. Runs on the Slint event loop (async-compat bridges reqwest's tokio),
    // so it can touch the Rc state directly without blocking the UI.
    ui.on_reload({
        let ui_handle = ui.as_weak();
        let library = library.clone();
        let results = results.clone();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let book_titles = book_titles.clone();
        move || {
            let ui = ui_handle.unwrap();
            ui.set_status_error(false);
            ui.set_status("Downloading indexes…".into());
            let ui_handle = ui_handle.clone();
            let library = library.clone();
            let results = results.clone();
            let setlists = setlists.clone();
            let editing = editing.clone();
            let book_titles = book_titles.clone();
            if let Err(e) = slint::spawn_local(async_compat::Compat::new(async move {
                let ui = ui_handle.unwrap();
                let download_err = match sync::download_indexes().await {
                    Ok(n) => {
                        log::info!("downloaded {n} index file(s)");
                        None
                    }
                    Err(e) => {
                        log::warn!("index download failed: {e}");
                        Some(e)
                    }
                };
                // Always rescan local files afterwards: installing a PDF is a
                // local action and must be picked up even when the index
                // download fails (e.g. offline).
                clear_search(&ui, &results);
                reload_library(&ui, &library);
                refresh_book_titles(&book_titles);
                refresh_books(&ui);
                // Installing a PDF can change a setlist song's availability.
                refresh_setlists(&ui, &setlists);
                refresh_editor(&ui, &setlists, &editing, &book_titles);
                // Report the download error last, so it isn't overwritten by the
                // idle status `reload_library` sets on success.
                if let Some(e) = download_err {
                    ui.set_status_error(true);
                    ui.set_status(format!("Download failed: {e}").into());
                }
            })) {
                log::error!("failed to schedule download: {e}");
            }
        }
    });

    ui.on_next_page({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move || {
            let ui = ui_handle.unwrap();
            let mut slot = viewer.borrow_mut();
            if let Some(state) = slot.as_mut()
                && state.count > 0
                && state.page + 1 < state.count
            {
                state.page += 1;
                show_page(&ui, state);
            }
        }
    });

    // The UI asks for a sharper rasterization once a zoom gesture settles (and
    // for the base width again when zoomed back out). Width changes only, so
    // no-ops are skipped; failures keep the current (blurrier) image.
    ui.on_render_zoomed({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move |zoom| {
            let ui = ui_handle.unwrap();
            let mut slot = viewer.borrow_mut();
            let Some(state) = slot.as_mut() else {
                return;
            };
            let width = (RENDER_WIDTH as f32 * zoom.clamp(1.0, MAX_RENDER_ZOOM)).round() as i32;
            if width == state.render_width {
                return;
            }
            let inverted = ui.get_viewer_inverted();
            match pdf::render_page(&state.path, state.page, width, inverted) {
                Ok(img) => {
                    ui.set_page_image(img);
                    state.render_width = width;
                }
                Err(e) => log::warn!("zoom re-render at width {width} failed: {e}"),
            }
        }
    });

    ui.on_prev_page({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move || {
            let ui = ui_handle.unwrap();
            let mut slot = viewer.borrow_mut();
            if let Some(state) = slot.as_mut()
                && state.page > 0
            {
                state.page -= 1;
                show_page(&ui, state);
            }
        }
    });

    // --- Setlists: create / rename / delete / edit / reorder / play. Every
    // mutation persists immediately (save_setlists) then refreshes the models.

    ui.on_create_setlist({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        move |name| {
            let ui = ui_handle.unwrap();
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            setlists.borrow_mut().push(setlist::Setlist {
                name,
                songs: Vec::new(),
            });
            save_setlists(&setlists);
            refresh_setlists(&ui, &setlists);
        }
    });

    // The name applies live as the editor's field is typed in. We deliberately
    // do NOT call `refresh_editor` here: that would push `editing-name` back into
    // the field mid-edit and jump the caret. Empty input is ignored so clearing
    // the field to retype keeps the last good name. Only the list view (which
    // shows the name) needs refreshing.
    ui.on_rename_setlist({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        move |idx, new_name| {
            let ui = ui_handle.unwrap();
            let new_name = new_name.trim().to_string();
            if new_name.is_empty() {
                return;
            }
            if let Some(sl) = setlists.borrow_mut().get_mut(idx as usize) {
                sl.name = new_name;
            }
            save_setlists(&setlists);
            refresh_setlists(&ui, &setlists);
        }
    });

    ui.on_delete_setlist({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        move |idx| {
            let ui = ui_handle.unwrap();
            let i = idx as usize;
            {
                let mut lists = setlists.borrow_mut();
                if i < lists.len() {
                    lists.remove(i);
                }
            }
            save_setlists(&setlists);
            refresh_setlists(&ui, &setlists);
        }
    });

    // Opens the setlist in the (readonly) songs view. The full editor with
    // reorder/remove and add-song search is one Edit-button tap further —
    // see `on_setlist_start_editing` below. Both paths land on the same
    // `editing` slot; the `setlist-editing` UI flag distinguishes them.
    ui.on_edit_setlist({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let add_hits = add_hits.clone();
        let book_titles = book_titles.clone();
        move |idx| {
            let ui = ui_handle.unwrap();
            *editing.borrow_mut() = Some(idx as usize);
            // Start in the readonly songs view, even if the previous open
            // setlist was closed while in edit mode.
            ui.set_setlist_editing(false);
            add_hits.borrow_mut().clear();
            ui.set_add_results(empty_results());
            refresh_editor(&ui, &setlists, &editing, &book_titles);
        }
    });

    // "Edit" button inside the songs view: switch to the full editor. The add
    // search starts empty — stale results from a previous edit session would be
    // confusing next to a different setlist's songs.
    ui.on_setlist_start_editing({
        let ui_handle = ui.as_weak();
        let add_hits = add_hits.clone();
        move || {
            let ui = ui_handle.unwrap();
            add_hits.borrow_mut().clear();
            ui.set_add_results(empty_results());
            ui.set_setlist_editing(true);
        }
    });

    ui.on_close_setlist_editor({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let book_titles = book_titles.clone();
        move || {
            let ui = ui_handle.unwrap();
            *editing.borrow_mut() = None;
            // Reset for the next setlist opened.
            ui.set_setlist_editing(false);
            refresh_editor(&ui, &setlists, &editing, &book_titles);
        }
    });

    // Play a song of the currently-open setlist (works from the readonly songs
    // view and from the editor). The whole setlist becomes the viewer's nav
    // list, so Prev/Next-result step through it in order from wherever we
    // started.
    ui.on_setlist_play_at({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let nav = nav.clone();
        let viewer = viewer.clone();
        let book_titles = book_titles.clone();
        move |song_idx| {
            let ui = ui_handle.unwrap();
            let Some(idx) = *editing.borrow() else {
                return;
            };
            let songs: Vec<Song> = {
                let lists = setlists.borrow();
                let Some(sl) = lists.get(idx) else {
                    return;
                };
                sl.songs
                    .iter()
                    .map(|s| Song {
                        title: s.title.clone(),
                        book: s.book.clone(),
                        file: db::resolve_pdf(&s.book).unwrap_or_default(),
                        page: s.page,
                    })
                    .collect()
            };
            if songs.is_empty() {
                return;
            }
            let start = (song_idx as usize).min(songs.len() - 1);
            // Playing an existing setlist, not building one: hide the Add button.
            ui.set_viewer_add_mode(false);
            *nav.borrow_mut() = songs;
            open_result_at(&ui, &nav, &viewer, &book_titles, start);
        }
    });

    ui.on_setlist_add_search({
        let ui_handle = ui.as_weak();
        let library = library.clone();
        let add_hits = add_hits.clone();
        let book_titles = book_titles.clone();
        move |text| {
            let ui = ui_handle.unwrap();
            let query = text.trim();
            if query.is_empty() {
                add_hits.borrow_mut().clear();
                ui.set_add_results(empty_results());
                return;
            }
            let lib = library.borrow();
            let titles = book_titles.borrow();
            let hits = db::search(&lib, query, SEARCH_LIMIT);
            let items: Vec<SongResult> = hits
                .iter()
                .map(|s| SongResult {
                    title: s.title.clone().into(),
                    subtitle: book_subtitle(&titles, &s.book, s.page).into(),
                })
                .collect();
            ui.set_add_results(Rc::new(VecModel::from(items)).into());
            *add_hits.borrow_mut() = hits.into_iter().cloned().collect();
        }
    });

    ui.on_setlist_add_song({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let add_hits = add_hits.clone();
        let book_titles = book_titles.clone();
        move |ri| {
            let ui = ui_handle.unwrap();
            let Some(song) = add_hits.borrow().get(ri as usize).cloned() else {
                return;
            };
            add_song_to_editing(&ui, &setlists, &editing, &book_titles, song);
        }
    });

    ui.on_preview_song({
        let ui_handle = ui.as_weak();
        let add_hits = add_hits.clone();
        let nav = nav.clone();
        let viewer = viewer.clone();
        let book_titles = book_titles.clone();
        move |ri| {
            let ui = ui_handle.unwrap();
            // add_hits are library songs (their PDF is installed), so the viewer
            // can render them straight away. The viewer navigates the whole add
            // search hit list (Prev/Next-result), so you can flip through the
            // candidates to compare before adding — same as the Search tab — and
            // offers an Add button so the chosen one goes straight in.
            ui.set_viewer_add_mode(true);
            *nav.borrow_mut() = add_hits.borrow().clone();
            open_result_at(&ui, &nav, &viewer, &book_titles, ri as usize);
        }
    });

    // Share the current song: export the current page (plus the next N-1 pages
    // if the user asked for more) into a small standalone PDF and hand it to
    // Android's share sheet. Filename is `<song title> - <book>.pdf` when both
    // are known, sanitized for filesystem use.
    ui.on_share_song({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        let nav = nav.clone();
        let book_titles = book_titles.clone();
        move |count| {
            let ui = ui_handle.unwrap();
            let Some((path, page, result_idx)) = viewer
                .borrow()
                .as_ref()
                .map(|s| (s.path.clone(), s.page, s.result_idx))
            else {
                return;
            };
            let song = nav.borrow().get(result_idx).cloned();
            let (song_title, book_stem) = song
                .as_ref()
                .map(|s| (s.title.clone(), s.book.clone()))
                .unwrap_or_default();
            let book_label = book_label(&book_titles.borrow(), &book_stem);
            let base = if song_title.is_empty() && book_label.is_empty() {
                format!("page-{}", page + 1)
            } else if book_label.is_empty() {
                song_title.clone()
            } else if song_title.is_empty() {
                book_label.clone()
            } else {
                format!("{song_title} - {book_label}")
            };
            let filename = format!("{}.pdf", sanitize_filename(&base));

            let dir = share_dir();
            if let Err(e) = std::fs::create_dir_all(&dir) {
                log::warn!("share: create_dir_all({}) failed: {e}", dir.display());
                ui.set_viewer_error(format!("Cannot prepare share folder: {e}").into());
                return;
            }
            // One share at a time — wipe leftovers so the app's private dir
            // can't accumulate every PDF the user ever shared.
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for e in entries.flatten() {
                    let _ = std::fs::remove_file(e.path());
                }
            }
            let dest = dir.join(&filename);
            let count_u16 = count.clamp(1, u16::MAX as i32) as u16;
            if let Err(e) = pdf::export_pages(&path, page, count_u16, &dest) {
                log::warn!("share: export_pages failed: {e:?}");
                ui.set_viewer_error(format!("Export failed: {e}").into());
                return;
            }
            #[cfg(target_os = "android")]
            {
                let subject = if song_title.is_empty() {
                    book_label.clone()
                } else {
                    song_title.clone()
                };
                if let Err(e) = share::share_pdf(&dest, &subject) {
                    log::warn!("share: launch failed: {e:?}");
                    ui.set_viewer_error(format!("Share failed: {e}").into());
                }
            }
            #[cfg(not(target_os = "android"))]
            {
                log::info!("shared PDF written to {}", dest.display());
            }
        }
    });

    // Add button inside the viewer (preview-to-add flow): add the song currently
    // on screen — nav[result_idx] — to the setlist being edited, without going
    // back to the list.
    ui.on_viewer_add_song({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let nav = nav.clone();
        let viewer = viewer.clone();
        let book_titles = book_titles.clone();
        move || {
            let ui = ui_handle.unwrap();
            let Some(song) = viewer
                .borrow()
                .as_ref()
                .and_then(|state| nav.borrow().get(state.result_idx).cloned())
            else {
                return;
            };
            add_song_to_editing(&ui, &setlists, &editing, &book_titles, song);
            ui.set_viewer_added(true);
        }
    });

    ui.on_setlist_remove_song({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let book_titles = book_titles.clone();
        move |i| {
            let ui = ui_handle.unwrap();
            let Some(idx) = *editing.borrow() else {
                return;
            };
            if let Some(sl) = setlists.borrow_mut().get_mut(idx) {
                let j = i as usize;
                if j < sl.songs.len() {
                    sl.songs.remove(j);
                }
            }
            save_setlists(&setlists);
            refresh_editor(&ui, &setlists, &editing, &book_titles);
            refresh_setlists(&ui, &setlists);
        }
    });

    ui.on_setlist_move_up({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let book_titles = book_titles.clone();
        move |i| {
            let ui = ui_handle.unwrap();
            let Some(idx) = *editing.borrow() else {
                return;
            };
            if let Some(sl) = setlists.borrow_mut().get_mut(idx) {
                setlist::move_up(&mut sl.songs, i as usize);
            }
            save_setlists(&setlists);
            refresh_editor(&ui, &setlists, &editing, &book_titles);
        }
    });

    ui.on_setlist_move_down({
        let ui_handle = ui.as_weak();
        let setlists = setlists.clone();
        let editing = editing.clone();
        let book_titles = book_titles.clone();
        move |i| {
            let ui = ui_handle.unwrap();
            let Some(idx) = *editing.borrow() else {
                return;
            };
            if let Some(sl) = setlists.borrow_mut().get_mut(idx) {
                setlist::move_down(&mut sl.songs, i as usize);
            }
            save_setlists(&setlists);
            refresh_editor(&ui, &setlists, &editing, &book_titles);
        }
    });

    ui.on_close_viewer({
        let ui_handle = ui.as_weak();
        let viewer = viewer.clone();
        move || {
            let ui = ui_handle.unwrap();
            ui.set_viewer_visible(false);
            ui.set_page_image(Image::default());
            ui.set_page_annotations(Rc::new(VecModel::<AnnotationItem>::default()).into());
            ui.set_page_rectangles(Rc::new(VecModel::<RectangleItem>::default()).into());
            *viewer.borrow_mut() = None;
        }
    });

    // First-launch UX: with no indexes present yet, fetch them automatically so
    // the Books tab lands on a populated list of real book names instead of a
    // bare "tap Reload" prompt. Deferred via a zero-delay timer so the event
    // loop is running by the time on_reload's spawn_local fires. Failures show
    // in the status line the same way a manual Reload would, so offline first
    // launch is visibly diagnosed rather than looking broken.
    if db::list_books().is_empty() {
        let ui_weak = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_reload();
            }
        });
    }

    log::debug!("calling run");
    ui.run()?;
    Ok(())
}
