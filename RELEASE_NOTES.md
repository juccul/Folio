# Folio 0.3.4

Both Linux and Windows move to 0.3.4 together with shapes you draw to size and a quicker, fixed tool wheel.

- **Shapes by dragging**: choosing a shape from the Shapes menu no longer inserts it right away. Drag on the page to place it at the size you want, with a live preview; it is then selected to move, resize or rotate. Drag elsewhere to draw another.
- **Tool wheel, hold and release**: hold W, the pen's lower button or a pad button set to the wheel, point at a tool and let go to choose it. A quick press still leaves the wheel open to click or tap.
- **Tool wheel, Pen**: choosing Pen after the highlighter now returns to the last pen you wrote with, instead of keeping the highlighter.

Windows x64 setup EXE and portable ZIP, Linux x86_64 Flatpak (signed remote and bundle), Linux desktop archive, signed `folio-update.json`, checksums and complete corresponding source.

Database schema remains 6 and document format remains 4. See [UPDATES.md](UPDATES.md) for installation and recovery.

# Folio 0.3.3

Both Linux and Windows move to 0.3.3 together with a shapes menu and a fix for snapped shapes.

- **Shapes menu**: a new Shapes button in the toolbar adds a line, arrow, rectangle, square, circle, ellipse, triangle or diamond with one click, in the current ink and already selected to move, resize or rotate. Draw freehand (S) is in the same menu.
- **Snapped shapes**: on pages with several pen strokes, the original stroke no longer shows on top of the shape it snapped to, or of handwriting converted to text or math.

Windows x64 setup EXE and portable ZIP, Linux x86_64 Flatpak (signed remote and bundle), Linux desktop archive, signed `folio-update.json`, checksums and complete corresponding source.

Database schema remains 6 and document format remains 4. See [UPDATES.md](UPDATES.md) for installation and recovery.

# Folio 0.3.2

Both Linux and Windows move to 0.3.2 together with an image resizing fix.

- **Image side handles**: stretching an image from a side handle changes only that side's axis again. A press a few pixels off the handle combined with slight pointer drift used to stretch or squash the other axis up to twentyfold while dragging and after release.

Windows x64 setup EXE and portable ZIP, Linux x86_64 Flatpak (signed remote and bundle), Linux desktop archive, signed `folio-update.json`, checksums and complete corresponding source.

Database schema remains 6 and document format remains 4. See [UPDATES.md](UPDATES.md) for installation and recovery.

# Folio 0.3.1

Both Linux and Windows move to 0.3.1 together, with page navigation for long documents, faster large-PDF scrolling and a Flatpak clipboard fix.

- **Clipboard paste in Flatpak on KDE Plasma**: text, images and copied Folio objects from other Wayland apps paste again. Folio now reads the clipboard over its own Wayland connection where the compositor hides the clipboard-manager protocol from sandboxed apps.
- **Page navigation**: click the footer's page count to type a page number and jump to it, and switch the pages sidebar to Sections to browse a PDF's chapters and sections and open them.
- **Large PDFs and rendering**: contiguous pages stream straight from the renderer with instant cancellation on scroll jumps, a prioritized page cache with direction-aware lookahead shares previews with the sidebar, zooming out no longer flickers, and blurred bars no longer band.
- **Interface polish**: the pages sidebar glides smoothly and opens on the current page, thumbnails lose their white corner rim, and the zoom label and tabs keep a steady width.

Windows x64 setup EXE and portable ZIP, Linux x86_64 Flatpak (signed remote and bundle), Linux desktop archive, signed `folio-update.json`, checksums and complete corresponding source.

Database schema remains 6 and document format remains 4. See [UPDATES.md](UPDATES.md) for installation and recovery.

# Folio 0.3.0

Both Linux and Windows move to 0.3.0 together, with a comprehensive bug-fixing and performance pass across the interface, ink engine, storage, export, recognition, and updaters.

- **Faster editing, scrolling, and large documents**: up to 4× faster bulk object replacement and undo, 1.75× faster stroke-segment cutting, faster 10k-stroke document loading and indexing, virtualized Pages sidebar and Font picker (eliminating thumbnail thrashing on 24+ page documents), bounded background task pool, LRU image caching, and layout listeners that avoid rebuilding the view while scrolling.
- **UI scaling, rendering, and stability**: fixed systemic UI-scale double-scaling across menus, popovers, sidebars, tool wheel, and dialogs; fixed a panic when editing multi-line LaTeX results in the Math panel and UTF-8 slicing in Export preview recoloring; fixed run-slot reuse when canvas layers reorder, SVG clip masking, middle-click tab closing, `ScrollHandle::set_offset`, inline text font families, and graceful flush on Windows logoff/shutdown.
- **Windows & Linux platform and updater reliability**: fixed Windows updater working-directory self-locks and transient antivirus rename races, bounded Windows single-instance named-pipe activation to prevent hangs, fixed Flatpak D-Bus EOF spin, fixed Windows SVG/PDF default font fallback (`Segoe UI`, `Arial`, `Times New Roman`, `Consolas`), supported Windows CRLF clipboard object paste and reserved filename checks, and fixed Windows/Wayland/X11 tablet cancellation and timestamp wrap bugs.
- **Storage, export, recognition, and Auto Math**: fixed cross-page move undo and undo-of-trash search re-indexing, eliminated N+1 SQL snapshot queries, preserved lazy PDF previews on notebook export/import, hardened `.frec` tensor bounds validation and SIMD attention kernels, and fixed Auto Math / SymPy parser edge cases (`2|-3|=`, leading-dot decimals, unbraced integral bounds, and huge Poisson inputs).

Windows x64 setup EXE and portable ZIP, Linux x86_64 Flatpak (signed remote and bundle), Linux desktop archive, signed `folio-update.json`, checksums and complete corresponding source.

Database schema remains 6 and document format remains 4. See [UPDATES.md](UPDATES.md) for installation and recovery.

# Folio 0.2.9

Both Linux and Windows move to 0.2.9 together, with anchored canvas zooming, more reliable auto-math and cursive recognition, and document-picker fixes.

- **Anchored trackpad & scrollwheel zoom**: unified trackpad pinch sensitivity across Linux and Windows, removed unintended canvas rotation during Linux trackpad pinches, and fixed scrollwheel and trackpad zoom anchoring so zooming in and out stays pinned to the pointer and matches GPUI's eased wheel feel.
- **Auto Math reliability**: improved recognition and evaluation of handwritten equations (including multi-beam fallback and single-stroke `1` normalization), prevented `+` crossbars from triggering false `=` detections, and tightened row/column isolation so closely spaced equations solve reliably without bleeding into neighbors.
- **Cursive handwriting recognition**: use un-smoothed raw strokes while skipping highlighter strokes, cluster dense cursive lines on core body spans with word-gap chunking, widen CTC beam search, and improve cursive lexicon rescoring for merged or split words.
- **Document picker (Ctrl+T)**: long document titles now truncate cleanly inside the preview pane instead of overflowing its right edge, and `Ctrl+N` creates a new notebook directly from the picker.

Windows x64 setup EXE and portable ZIP, Linux x86_64 Flatpak (signed remote and bundle), Linux desktop archive, signed `folio-update.json`, checksums and complete corresponding source.

Database schema remains 6 and document format remains 4. See [UPDATES.md](UPDATES.md) for installation and recovery.

# Folio 0.2.8

Both Linux and Windows move to 0.2.8 together, including the 0.2.7 Linux application-id fix.

- **Tool wheel pen types**: add specific pen types (**Ballpoint**, **Fountain**, **Pencil**, **Marker**, **Highlighter**) directly to the tool wheel in Settings → Writing, in any clockwise order alongside general tools, with a distinct fountain nib icon and adaptive wheel sizing for larger sets.
- **Library sidebar highlight**: the active highlight now glides cleanly between top-level sections and folders inside one shared scroll viewport instead of being clipped at the Folders boundary, and folder rows use a full-width rounded focus ring.
- **Settings top bar**: reduced header padding and button size so the bar cleanly fits the title.
- **Linux desktop icon** (from 0.2.7): Folio reports `io.github.folio.Notes` as its Wayland `app_id` and X11 `WM_CLASS`.

Windows x64 setup EXE and portable ZIP, Linux x86_64 Flatpak (signed remote and bundle), Linux desktop archive, signed `folio-update.json`, checksums and complete corresponding source.

Database schema remains 6 and document format remains 4. See [UPDATES.md](UPDATES.md) for installation and recovery.

# Folio 0.2.7

Linux hotfix. Folio's window reports its application id (`io.github.folio.Notes`) to the desktop again, so Wayland and X11 desktops show Folio's icon in the dock, task switcher and window list instead of a generic one, and window rules match it. 0.2.6 lost this when the interface moved to Rune.

Linux x86_64 Flatpak (through the signed remote and as a bundle), desktop archive, checksums and complete corresponding source. Windows is unchanged and stays on 0.2.6.

# Folio 0.2.6

Folio's interface moves from GPUI to the [Rune](https://github.com/anomalyco/rune) UI toolkit. Your libraries, notes, preferences and recognition models carry over unchanged, and 0.2.5 updates to 0.2.6 in place.

- **Faster and lighter**: the interface and the canvas draw on the GPU. In our measurements it reaches its first frame as fast as 0.2.5 or faster (up to about a quarter faster on a new library) and needs roughly a third of the private memory; idle windows stop drawing.
- **Tour of smart ink**: a full-window walkthrough of circle to select, scratch out, hold for shapes, auto math, convert, solve and find, each step playing a clip of the real app, over a dot grid that ripples under your pointer. It opens once after this update and in new libraries, and stays available in Help and in Settings → Writing.
- **Menus that morph**: dialogs chosen from a menu (rename, new folder, recognition review, pickers) grow out of the menu instead of opening a second window; menus grow from what opened them and shrink back into it. Selecting ink with a loop morphs the loop into the selection box.
- **Library**: the search button widens into a bar that filters documents by title as you type; empty folders and the library read cleaner; the document picker (Ctrl+T) previews the chosen document's cover.
- **Canvas**: the page glides to its new centre when a sidebar opens or closes; Linux draws its own window frame again.
- **Fixes**: on Windows, fast pen lifts no longer drop the end of a stroke, and digitizers with an offset origin map to the right place; importing a file with a blank name no longer closes Folio; the update check no longer keeps the window busy while it runs; a stopped update service is reported instead of checking forever; the Windows update helper no longer refuses to run when another user's Python tool is open.

Windows x64 setup EXE and portable ZIP, Linux x86_64 Flatpak, checksums and complete corresponding source are published together with the bundled `recognition/` models. Updates remain signed and user-initiated.

Database schema remains 6 and document format remains 4. See [UPDATES.md](UPDATES.md) for installation and recovery.
