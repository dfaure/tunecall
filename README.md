# TuneCall

This application lets the user search a collection of (scanned) fake-book PDFs
by song title and opens the matching book at the right page.

The song index is produced offline by a separate tool, [`indexer/`](indexer/README.md).

## Screenshots

TuneCall is designed for tablets. Search a song across every book, open it at the
right page, and organize your sets:

<table>
  <tr>
    <td><img src="docs/screenshot-tablet-search.jpg" alt="Searching for a song" width="240"></td>
    <td><img src="docs/screenshot-tablet-pdfviewer.jpg" alt="Viewing a page" width="240"></td>
    <td><img src="docs/screenshot-tablet-setlists.jpg" alt="Setlists" width="240"></td>
    <td><img src="docs/screenshot-tablet-setlist-edit.jpg" alt="Editing a setlist" width="240"></td>
  </tr>
  <tr>
    <td align="center">Search</td>
    <td align="center">Page viewer</td>
    <td align="center">Setlists</td>
    <td align="center">Editing a setlist</td>
  </tr>
</table>

## How it works

- PDFs live in `<data-dir>/pdfs/`. On desktop `<data-dir>` is
  `dirs::data_dir()/tunecall` (e.g. `~/.local/share/tunecall`); on Android it is
  the app-specific data path; on iOS the PDFs go straight into the app's
  `Documents/` folder, which the Files app shows. On desktop, the folder
  picked with **Choose folder…** is searched as well; if a book is in both
  places, the one in `<data-dir>/pdfs/` is used.
- Each book `<name>.PDF` (in `<data-dir>/pdfs/`) has an index `<name>.db`: a
  SQLite file with `songs(title TEXT, page INTEGER)`, where `page` is the
  0-based page to render. The index is read from `pdfs/` first (locally
  authored), then from `<data-dir>/downloaded/` (fetched by **Reload**) — so a
  download never clobbers an index you're working on. The viewer loads every
  book's index and searches across all of them.
- Picking a result opens that book's PDF at the stored page. Pages are rendered
  with [pdfium](https://pdfium.googlesource.com/pdfium/) via `pdfium-render`.

The books are scanned images with no text layer, so the per-PDF indexes are
built by transcribing each book's table of contents (reading the rendered TOC
pages — the scans are too degraded for reliable OCR) — see `indexer/`. The DB
stores the actual 0-based render page, so the viewer just renders it.

### pdfium library

`pdfium-render` binds to the pdfium shared library **at runtime**, so building
does not require it, but running does. Get a prebuilt binary from
[bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries) and
either install it system-wide or drop it next to the executable:

- Linux: `libpdfium.so`   Windows: `pdfium.dll`   macOS: `libpdfium.dylib`
- Android: place `libpdfium.so` for each ABI under `app/src/main/jniLibs/<abi>/`
  so Gradle packages it into the APK.

### Technology

This application is built in Rust with [Slint](https://slint.rs/) for the
user interface. Cross-platform: desktop, Android and iPad.

## Compiling

### Desktop

```
cargo run
```

### Building on an Android tablet directly

First, follow the steps at https://github.com/dfaure/rust-android-hello-world

To build the native library for Android, point Cargo at the Android backend
feature instead of the desktop one, then let Gradle package the APK:

```
cargo build --lib --target aarch64-linux-android \
    --no-default-features \
    --features slint/backend-android-activity-06
./gradlew build
```

(See `Cargo.toml` for the desktop vs. Android feature comments.)

## Usage

TuneCall doesn't include any sheet music: it makes **your own** scanned
fake-book PDFs searchable.

1. Open the **Books** tab. It lists every book TuneCall has an index for, each
   with a short code under its title, such as `realbk1h`.
2. Add your PDF of a book, **named after that code** (`realbk1h.pdf`;
   capitalization doesn't matter):
   - **Android:** tap **Import** and pick a folder holding your PDFs, or copy
     them over USB into
     `Android/data/com.tunecall.app/files/pdfs/` (choose *File transfer* on
     the device when you plug it in).
   - **iPad:** in the Files app, go to *On My iPad → TuneCall* and put them
     there, or copy them from a Mac with Finder (device → *Files* →
     TuneCall).
   - **Desktop:** copy them into `<data-dir>/pdfs/` (see above), or tap
     **Choose folder…** and pick the folder you keep them in. It can
     be in iCloud Drive, for example.
3. Tap **Reload** (Import does this by itself). The book changes from
   "PDF missing" to "installed", and its songs become searchable.

### Publishing / syncing the song indexes

The PDFs can't be published (copyright), but the small `.db` indexes can. The
app downloads them on demand so you don't have to re-copy them after every fix:

1. (Re)generate the indexes with the indexer (see `indexer/`).
2. Upload them: `indexer/upload-indexes.sh` — pushes every `<book>.db` plus an
   `index.txt` manifest to `ftp.davidfaure.fr/tunecall` via ncftp's `davidfaure`
   bookmark (which stores the credentials).
3. On any device (Android or another Linux machine), tap **Reload** — it
   downloads `index.txt` and each listed `.db` from
   `http://www.davidfaure.fr/tunecall/` into `<data-dir>/downloaded/`, then
   re-reads the library. Locally authored indexes in `pdfs/` take precedence, so
   on the authoring machine Reload won't overwrite work you haven't uploaded.

