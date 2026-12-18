//! Original PDFs with lazy, bounded Poppler previews. Metadata and passwords are
//! handled in Rust; only requested pages are rendered on document workers.
use folio_document::*;
use std::{
    io::{BufRead, BufReader, Read},
    path::Path,
    time::Duration,
};
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("PDF import: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("This PDF needs a password")]
    PasswordRequired,
}
fn inherited(document: &lopdf::Document, id: lopdf::ObjectId, key: &[u8]) -> Option<lopdf::Object> {
    let mut id = id;
    for _ in 0..64 {
        let dict = document.get_dictionary(id).ok()?;
        if let Ok(value) = dict.get(key) {
            return Some(value.clone());
        }
        id = dict.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}
pub fn import(path: &Path, assets: &Path) -> Result<Vec<Page>, Error> {
    import_with_password(path, assets, None)
}
pub fn import_with_password(
    path: &Path,
    assets: &Path,
    password: Option<&str>,
) -> Result<Vec<Page>, Error> {
    let metadata =
        lopdf::Document::load_metadata(path).map_err(|e| Error::Invalid(e.to_string()))?;
    let encrypted = metadata.encrypted;
    // The password-aware loader decrypts raw objects and object streams while
    // parsing; loading first and decrypting later can omit encrypted page trees.
    let mut document = if encrypted {
        lopdf::Document::load_with_password(path, password.unwrap_or("")).map_err(|e| match e {
            lopdf::Error::Decryption(_) | lopdf::Error::InvalidPassword => Error::PasswordRequired,
            lopdf::Error::IO(io) => Error::Io(io),
            other => Error::Invalid(other.to_string()),
        })?
    } else {
        lopdf::Document::load(path).map_err(|e| Error::Invalid(e.to_string()))?
    };
    let source_pages = document.get_pages();
    if source_pages.is_empty() {
        return Err(Error::Invalid("PDF has no pages".into()));
    }
    let resolve_box = |page_id: lopdf::ObjectId, key: &[u8]| -> Result<Option<[f32; 4]>, Error> {
        let Some(mut value) = inherited(&document, page_id, key) else {
            return Ok(None);
        };
        if let lopdf::Object::Reference(id) = value {
            value = document
                .get_object(id)
                .map_err(|e| Error::Invalid(e.to_string()))?
                .clone();
        }
        let values = value
            .as_array()
            .map_err(|e| Error::Invalid(e.to_string()))?;
        if values.len() < 4 {
            return Err(Error::Invalid("Invalid PDF page box".into()));
        }
        let n = |i: usize| -> Result<f32, Error> {
            values[i]
                .as_float()
                .map_err(|e| Error::Invalid(e.to_string()))
        };
        let (x0, y0, x1, y1) = (n(0)?, n(1)?, n(2)?, n(3)?);
        Ok(Some([x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)]))
    };
    let resolve_obj = |obj: lopdf::Object| -> Option<lopdf::Object> {
        if let lopdf::Object::Reference(id) = obj {
            document.get_object(id).ok().cloned()
        } else {
            Some(obj)
        }
    };
    // Validate every page's geometry before writing any files into `assets/`.
    let mut specs = Vec::with_capacity(source_pages.len());
    for (number, page_id) in source_pages {
        let media = resolve_box(page_id, b"MediaBox")?;
        let crop = resolve_box(page_id, b"CropBox")?;
        let rect = match (media, crop) {
            (Some(m), Some(c)) => [
                m[0].max(c[0]),
                m[1].max(c[1]),
                m[2].min(c[2]),
                m[3].min(c[3]),
            ],
            (None, Some(c)) => c,
            (Some(m), None) => m,
            (None, None) => return Err(Error::Invalid("PDF page has no size".into())),
        };
        let unit = inherited(&document, page_id, b"UserUnit")
            .and_then(&resolve_obj)
            .and_then(|v| v.as_float().ok())
            .filter(|v| v.is_finite() && *v > 0.)
            .unwrap_or(1.);
        let (mut width, mut height) = ((rect[2] - rect[0]) * unit, (rect[3] - rect[1]) * unit);
        let rotation = inherited(&document, page_id, b"Rotate")
            .and_then(&resolve_obj)
            .and_then(|v| v.as_i64().ok())
            .unwrap_or(0)
            .rem_euclid(360);
        if rotation == 90 || rotation == 270 {
            std::mem::swap(&mut width, &mut height);
        }
        if !width.is_finite() || !height.is_finite() || width <= 0. || height <= 0. {
            return Err(Error::Invalid("Invalid PDF page size".into()));
        }
        specs.push((number, width, height));
    }
    let id = Id::new_v4();
    let original = folio_platform::copy_asset(path, assets, &id.to_string(), "pdf")?;
    let name = if encrypted {
        let unlocked = assets.join(format!("{id}-unlocked.pdf"));
        let temporary = assets.join(format!("{id}-unlocking.tmp"));
        let saved = (|| -> Result<(), Error> {
            document
                .save(&temporary)
                .map_err(|e| Error::Invalid(e.to_string()))?;
            folio_platform::publish_file(&temporary, &unlocked)?;
            Ok(())
        })();
        if let Err(error) = saved {
            let _ = std::fs::remove_file(&temporary);
            let _ = std::fs::remove_file(&original);
            return Err(error);
        }
        unlocked.file_name().unwrap().to_string_lossy().into_owned()
    } else {
        original.file_name().unwrap().to_string_lossy().into_owned()
    };
    let mut pages = Vec::with_capacity(specs.len());
    for (number, width, height) in specs {
        let mut page = Page::new();
        page.properties = PageProperties {
            bookmark: None,
            width: width * 96. / 72.,
            height: height * 96. / 72.,
            paper: Paper::Blank,
            infinite: false,
            color: None,
            pdf: Some(PdfBackground {
                asset: name.clone(),
                page: number,
                preview_asset: Some(format!("{id}-page-{number}.png")),
            }),
        };
        pages.push(page);
    }
    Ok(pages)
}
pub fn render_preview(background: &PdfBackground, assets: &Path) -> Result<(), Error> {
    render_preview_scaled(background, assets, 2400)
}
pub fn render_preview_scaled(
    background: &PdfBackground,
    assets: &Path,
    size: u32,
) -> Result<(), Error> {
    let preview = background
        .preview_asset
        .as_deref()
        .ok_or_else(|| Error::Invalid("Missing preview name".into()))?;
    let source = checked_asset(assets, &background.asset)?;
    let target = checked_asset(assets, preview)?;
    if target.is_file() {
        return Ok(());
    }
    let stem = assets.join(format!(".preview-{}", Id::new_v4()));
    let generated = stem.with_extension("png");
    let result = (|| {
        folio_platform::run(
            folio_platform::command(folio_platform::tool_path("pdftoppm"))
                .args([
                    "-f",
                    &background.page.to_string(),
                    "-l",
                    &background.page.to_string(),
                    "-singlefile",
                    "-cropbox",
                    "-scale-to",
                    &size.clamp(64, 2400).to_string(),
                    "-png",
                ])
                .arg(source)
                .arg(&stem),
            None,
            Duration::from_secs(30),
        )?;
        if let Err(error) = folio_platform::publish_file(&generated, &target) {
            if target.is_file() {
                // Another worker concurrently published the same preview (Windows sharing error).
                let _ = std::fs::remove_file(&generated);
                return Ok(());
            }
            return Err(error.into());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(generated);
    }
    result
}

/// A PDF page rasterized to straight-alpha RGBA in memory.
pub struct RenderedPage {
    pub page: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

const MAX_RENDER_PIXELS: u64 = 64_000_000;

/// Stream a contiguous inclusive range of PDF pages directly to straight-alpha
/// RGBA via `pdftoppm` raw PPM output, avoiding PNG compression, disk writes,
/// and per-page xref reparsing. Calls `on_spawn` with a [`folio_platform::KillHandle`]
/// so callers can preempt the subprocess immediately, and invokes `on_page` as
/// each page finishes rendering.
#[allow(clippy::too_many_arguments)]
pub fn render_pages_rgba(
    assets: &Path,
    asset: &str,
    first_page: u32,
    last_page: u32,
    size: u32,
    cancelled: &dyn Fn() -> bool,
    on_spawn: impl FnOnce(folio_platform::KillHandle),
    mut on_page: impl FnMut(RenderedPage),
) -> Result<(), Error> {
    if first_page == 0 || last_page < first_page {
        return Err(Error::Invalid("Invalid PDF page range".into()));
    }
    if cancelled() {
        return Ok(());
    }
    let source = checked_asset(assets, asset)?;
    if !source.is_file() {
        return Err(Error::Invalid("Missing PDF source asset".into()));
    }
    let mut command = folio_platform::command(folio_platform::tool_path("pdftoppm"));
    command
        .args([
            "-f",
            &first_page.to_string(),
            "-l",
            &last_page.to_string(),
            "-cropbox",
            "-scale-to",
            &size.clamp(64, 2400).to_string(),
        ])
        .arg(&source);
    let mut child = folio_platform::spawn_managed(&mut command)?;
    on_spawn(child.kill_handle());
    if cancelled() {
        child.kill_and_wait();
        return Ok(());
    }
    let stdout = child
        .take_stdout()
        .ok_or_else(|| Error::Invalid("pdftoppm did not open stdout".into()))?;
    let mut reader = BufReader::with_capacity(256 * 1024, stdout);
    let mut scratch = Vec::new();
    let mut current_page = first_page;
    let mut rendered_any = false;
    while current_page <= last_page {
        if cancelled() {
            child.kill_and_wait();
            return Ok(());
        }
        let header = match read_ppm_header(&mut reader) {
            Ok(Some(header)) => header,
            Ok(None) => break,
            Err(_) if cancelled() => {
                child.kill_and_wait();
                return Ok(());
            }
            Err(error) => {
                child.kill_and_wait();
                return Err(error);
            }
        };
        let (channels, width, height) = header;
        let pixels = (width as u64)
            .checked_mul(height as u64)
            .filter(|&n| n > 0 && n <= MAX_RENDER_PIXELS)
            .ok_or_else(|| Error::Invalid("PDF page raster exceeds size limit".into()))?;
        let raw_len = (pixels as usize)
            .checked_mul(channels)
            .ok_or_else(|| Error::Invalid("PDF page raster overflow".into()))?;
        scratch.resize(raw_len, 0);
        if let Err(error) = reader.read_exact(&mut scratch) {
            if cancelled() {
                child.kill_and_wait();
                return Ok(());
            }
            child.kill_and_wait();
            return Err(Error::Io(error));
        }
        if cancelled() {
            child.kill_and_wait();
            return Ok(());
        }
        let rgba_len = (pixels as usize)
            .checked_mul(4)
            .ok_or_else(|| Error::Invalid("PDF RGBA buffer overflow".into()))?;
        let mut rgba = Vec::with_capacity(rgba_len);
        if channels == 3 {
            for &[r, g, b] in scratch.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        } else {
            for &g in &scratch {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        rendered_any = true;
        on_page(RenderedPage {
            page: current_page,
            width,
            height,
            rgba,
        });
        current_page = current_page.saturating_add(1);
    }
    drop(reader);
    if cancelled() {
        child.kill_and_wait();
        return Ok(());
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(Error::Invalid(format!(
            "PDF renderer exited with {status}"
        )));
    }
    if !rendered_any {
        return Err(Error::Invalid("PDF page could not be rendered".into()));
    }
    Ok(())
}

fn read_ppm_token(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut byte = [0u8; 1];
    // Skip leading ASCII whitespace and `# ... \n` comments.
    loop {
        match reader.read(&mut byte)? {
            0 => return Ok(None),
            _ if byte[0].is_ascii_whitespace() => continue,
            _ if byte[0] == b'#' => {
                loop {
                    if reader.read(&mut byte)? == 0 || byte[0] == b'\n' {
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    let mut token = Vec::with_capacity(16);
    token.push(byte[0]);
    while token.len() < 64 {
        match reader.read(&mut byte)? {
            0 => break,
            // Consume exactly one trailing whitespace byte (critical after maxval).
            _ if byte[0].is_ascii_whitespace() => break,
            _ => token.push(byte[0]),
        }
    }
    String::from_utf8(token)
        .map(Some)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "Invalid PPM header"))
}

fn read_ppm_header(reader: &mut impl BufRead) -> Result<Option<(usize, u32, u32)>, Error> {
    let Some(magic) = read_ppm_token(reader)? else {
        return Ok(None);
    };
    let channels = match magic.as_str() {
        "P6" => 3usize,
        "P5" => 1usize,
        _ => return Err(Error::Invalid(format!("Unsupported PPM magic: {magic}"))),
    };
    let parse_u32 = |token: Option<String>| -> Result<u32, Error> {
        token
            .ok_or_else(|| Error::Invalid("Truncated PPM header".into()))?
            .parse::<u32>()
            .map_err(|_| Error::Invalid("Invalid PPM dimension".into()))
    };
    let width = parse_u32(read_ppm_token(reader)?)?;
    let height = parse_u32(read_ppm_token(reader)?)?;
    let maxval = parse_u32(read_ppm_token(reader)?)?;
    if maxval != 255 {
        return Err(Error::Invalid(format!("Unsupported PPM maxval: {maxval}")));
    }
    Ok(Some((channels, width, height)))
}

/// One entry of a PDF's outline (its bookmarks: chapters and sections).
#[derive(Clone, Debug, PartialEq)]
pub struct OutlineEntry {
    /// Nesting depth; top-level entries are 0.
    pub level: usize,
    pub title: String,
    /// The PDF page the entry points at (1-based, as [`PdfBackground::page`]),
    /// or `None` when its destination cannot be resolved to a page.
    pub page: Option<u32>,
}

/// Entries beyond this are ignored; nesting beyond this depth is skipped.
const MAX_OUTLINE_ENTRIES: usize = 20_000;
const MAX_OUTLINE_DEPTH: usize = 32;

/// Reads the outline of the PDF asset `asset` in `assets`. A PDF without one
/// gives an empty list. Malformed entries are skipped rather than failing
/// the whole outline.
pub fn outline(assets: &Path, asset: &str) -> Result<Vec<OutlineEntry>, Error> {
    let path = checked_asset(assets, asset)?;
    let document = lopdf::Document::load(&path).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(read_outline(&document))
}

fn read_outline(document: &lopdf::Document) -> Vec<OutlineEntry> {
    use lopdf::Object;
    use std::collections::{HashMap, HashSet};
    let deref = |object: &Object| -> Option<Object> {
        let mut object = object.clone();
        for _ in 0..8 {
            match object {
                Object::Reference(id) => object = document.get_object(id).ok()?.clone(),
                other => return Some(other),
            }
        }
        None
    };
    let get = |dict: &lopdf::Dictionary, key: &[u8]| dict.get(key).ok().and_then(deref);
    let Ok(catalog) = document.catalog() else {
        return Vec::new();
    };
    let Some(Object::Dictionary(root)) = get(catalog, b"Outlines") else {
        return Vec::new();
    };
    let pages: HashMap<lopdf::ObjectId, u32> = document
        .get_pages()
        .into_iter()
        .map(|(number, id)| (id, number))
        .collect();
    let page_count = pages.len() as u32;
    // Named destinations: the old /Dests dictionary and the /Names name tree.
    let mut named: HashMap<Vec<u8>, Object> = HashMap::new();
    if let Some(Object::Dictionary(dests)) = get(catalog, b"Dests") {
        for (key, value) in dests.iter() {
            named.insert(key.clone(), value.clone());
        }
    }
    if let Some(Object::Dictionary(names)) = get(catalog, b"Names")
        && let Some(Object::Dictionary(tree)) = get(&names, b"Dests")
    {
        let mut stack = vec![(tree, 0)];
        let mut visited = 0;
        while let Some((node, depth)) = stack.pop() {
            visited += 1;
            if visited > 100_000 || depth > MAX_OUTLINE_DEPTH {
                break;
            }
            if let Some(Object::Array(pairs)) = get(&node, b"Names") {
                for pair in pairs.chunks(2) {
                    if let [key, value] = pair
                        && let Some(Object::String(key, _)) = deref(key)
                    {
                        named.insert(key, value.clone());
                    }
                }
            }
            if let Some(Object::Array(kids)) = get(&node, b"Kids") {
                for kid in &kids {
                    if let Some(Object::Dictionary(kid)) = deref(kid) {
                        stack.push((kid, depth + 1));
                    }
                }
            }
        }
    }
    let destination_page = |destination: &Object| -> Option<u32> {
        let mut destination = deref(destination)?;
        for _ in 0..8 {
            destination = match destination {
                Object::Array(items) => {
                    return match items.first()? {
                        Object::Reference(id) => pages.get(id).copied(),
                        // Some writers use a 0-based page index.
                        Object::Integer(index) => u32::try_from(*index)
                            .ok()
                            .map(|i| i + 1)
                            .filter(|n| *n <= page_count),
                        _ => None,
                    };
                }
                Object::Dictionary(dict) => get(&dict, b"D")?,
                Object::String(key, _) | Object::Name(key) => deref(named.get(&key)?)?,
                _ => return None,
            };
        }
        None
    };
    let item_page = |item: &lopdf::Dictionary| -> Option<u32> {
        if let Ok(destination) = item.get(b"Dest") {
            return destination_page(destination);
        }
        let Some(Object::Dictionary(action)) = get(item, b"A") else {
            return None;
        };
        match get(&action, b"S") {
            Some(Object::Name(kind)) if kind == b"GoTo" => destination_page(action.get(b"D").ok()?),
            _ => None,
        }
    };
    let title = |item: &lopdf::Dictionary| -> String {
        let Some(object) = get(item, b"Title") else {
            return String::new();
        };
        let text = lopdf::decode_text_string(&object).unwrap_or_else(|_| {
            object
                .as_str()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_default()
        });
        // Titles often carry line breaks and padding from the source.
        text.trim_start_matches('\u{feff}')
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut entries = Vec::new();
    let mut seen: HashSet<lopdf::ObjectId> = HashSet::new();
    // Depth-first in reading order: (the next sibling to visit, its level).
    let mut stack: Vec<(Object, usize)> = root
        .get(b"First")
        .ok()
        .map(|first| vec![(first.clone(), 0)])
        .unwrap_or_default();
    while let Some((node, level)) = stack.pop() {
        if entries.len() >= MAX_OUTLINE_ENTRIES {
            break;
        }
        // Items are indirect objects; a cycle among them must not loop.
        if let Object::Reference(id) = node
            && !seen.insert(id)
        {
            continue;
        }
        let Some(Object::Dictionary(item)) = deref(&node) else {
            continue;
        };
        if let Ok(next) = item.get(b"Next") {
            stack.push((next.clone(), level));
        }
        if level < MAX_OUTLINE_DEPTH
            && let Ok(first) = item.get(b"First")
        {
            stack.push((first.clone(), level + 1));
        }
        let title = title(&item);
        let page = item_page(&item);
        if !title.is_empty() || page.is_some() {
            entries.push(OutlineEntry { level, title, page });
        }
    }
    entries
}

fn checked_asset(assets: &Path, name: &str) -> Result<std::path::PathBuf, Error> {
    let p = Path::new(name);
    let mut components = p.components();
    let single_normal = matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none();
    if name.is_empty() || p.is_absolute() || !single_normal {
        return Err(Error::Invalid("Invalid PDF asset name".into()));
    }
    Ok(assets.join(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{Dictionary, Document, Object, Stream, dictionary};
    fn source(count: usize) -> Document {
        let mut doc = Document::with_version("1.7");
        let parent = doc.new_object_id();
        let mut kids = Vec::new();
        for _ in 0..count {
            let content = doc.add_object(Stream::new(
                Dictionary::new(),
                b"0 0 1 rg 20 20 80 80 re f".to_vec(),
            ));
            let page =
                doc.add_object(dictionary! {"Type"=>"Page","Parent"=>parent,"Contents"=>content});
            kids.push(Object::Reference(page));
        }
        doc.set_object(parent,dictionary! {"Type"=>"Pages","Kids"=>kids,"Count"=>count as i64,"MediaBox"=>vec![0.into(),0.into(),300.into(),400.into()],"Resources"=>Dictionary::new()});
        let catalog = doc.add_object(dictionary! {"Type"=>"Catalog","Pages"=>parent});
        doc.trailer.set("Root", catalog);
        doc
    }
    #[test]
    fn outline_resolves_direct_named_and_action_destinations() {
        let mut doc = source(4);
        let ids = doc.get_pages();
        let outlines = doc.new_object_id();
        let (one, one_one, two) = (doc.new_object_id(), doc.new_object_id(), doc.new_object_id());
        // A direct destination with a padded, multi-line title.
        doc.set_object(one, dictionary! {
            "Title" => Object::string_literal("  Chapter\n 1 "), "Parent" => outlines,
            "Dest" => vec![ids[&1].into(), "Fit".into()],
            "First" => one_one, "Last" => one_one, "Next" => two,
        });
        // A GoTo action to a name in the /Names tree, titled in UTF-16.
        doc.set_object(one_one, dictionary! {
            "Title" => lopdf::text_string("Über 1.1"), "Parent" => one,
            "A" => dictionary! {"S" => "GoTo", "D" => Object::string_literal("sec")},
        });
        // A name in the old /Dests dictionary; its Next loops back to the
        // first item, which must not repeat it.
        doc.set_object(two, dictionary! {
            "Title" => Object::string_literal("Chapter 2"), "Parent" => outlines,
            "Dest" => "ch2", "Prev" => one, "Next" => one,
        });
        doc.set_object(outlines, dictionary! {"Type" => "Outlines", "First" => one, "Last" => two});
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let catalog = doc.get_dictionary_mut(root).unwrap();
        catalog.set("Outlines", outlines);
        catalog.set("Dests", dictionary! {"ch2" => vec![ids[&4].into(), "Fit".into()]});
        catalog.set("Names", dictionary! {"Dests" => dictionary! {
            "Names" => vec![Object::string_literal("sec"), dictionary! {"D" => vec![ids[&2].into(), "Fit".into()]}.into()],
        }});
        let entry = |level, title: &str, page| OutlineEntry { level, title: title.into(), page };
        assert_eq!(
            read_outline(&doc),
            vec![
                entry(0, "Chapter 1", Some(1)),
                entry(1, "Über 1.1", Some(2)),
                entry(0, "Chapter 2", Some(4)),
            ]
        );
        assert!(read_outline(&source(2)).is_empty());
    }
    #[test]
    fn crop_and_rotation_have_matching_preview_dimensions_and_page_order() {
        let root = std::env::temp_dir().join(format!("folio-crop-pdf-{}", Id::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut doc = source(3);
        let ids = doc.get_pages();
        let p = doc.get_dictionary_mut(ids[&2]).unwrap();
        p.set(
            "CropBox",
            vec![50.into(), 50.into(), 250.into(), 150.into()],
        );
        p.set("Rotate", 90);
        doc.save(root.join("source.pdf")).unwrap();
        let pages = import(&root.join("source.pdf"), &root.join("assets")).unwrap();
        assert_eq!(
            pages
                .iter()
                .map(|p| p.properties.pdf.as_ref().unwrap().page)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let props = &pages[1].properties;
        assert!((props.width - 100. * 96. / 72.).abs() < 0.01);
        assert!((props.height - 200. * 96. / 72.).abs() < 0.01);
        let bg = props.pdf.as_ref().unwrap();
        render_preview(bg, &root.join("assets")).unwrap();
        let png =
            std::fs::read(root.join("assets").join(bg.preview_asset.as_ref().unwrap())).unwrap();
        let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert!((width as f32 / height as f32 - props.width / props.height).abs() < 0.01);
        // Streaming RGBA range rendering produces matching dimensions in memory
        // without creating PNG preview files for untouched pages, and stops
        // cleanly when cancelled mid-range.
        let mut streamed = Vec::new();
        render_pages_rgba(
            &root.join("assets"),
            &bg.asset,
            1,
            3,
            480,
            &|| false,
            |_| {},
            |page| streamed.push((page.page, page.width, page.height, page.rgba.len())),
        )
        .unwrap();
        assert_eq!(streamed.len(), 3);
        assert_eq!(
            streamed.iter().map(|(p, _, _, _)| *p).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let (_, sw, sh, slen) = streamed[1];
        assert_eq!(sw.max(sh), 480);
        assert_eq!(slen, (sw as usize) * (sh as usize) * 4);
        assert!((sw as f32 / sh as f32 - props.width / props.height).abs() < 0.02);

        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let kill_slot: std::sync::Mutex<Option<folio_platform::KillHandle>> =
            std::sync::Mutex::new(None);
        let mut partial = Vec::new();
        render_pages_rgba(
            &root.join("assets"),
            &bg.asset,
            1,
            3,
            480,
            &|| cancelled.load(std::sync::atomic::Ordering::Acquire),
            |kill| {
                *kill_slot.lock().unwrap() = Some(kill);
            },
            |page| {
                partial.push(page.page);
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                if let Some(kill) = kill_slot.lock().unwrap().as_ref() {
                    kill.kill();
                }
            },
        )
        .unwrap();
        assert_eq!(partial, vec![1]);
        assert!(
            pages[0]
                .properties
                .pdf
                .as_ref()
                .unwrap()
                .preview_asset
                .as_ref()
                .is_some_and(|name| !root.join("assets").join(name).exists())
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn large_pdf_import_is_lazy_and_has_no_500_page_limit() {
        let root = std::env::temp_dir().join(format!("folio-lazy-pdf-{}", Id::new_v4()));
        std::fs::create_dir(&root).unwrap();
        source(501).save(root.join("source.pdf")).unwrap();
        let pages = import(&root.join("source.pdf"), &root.join("assets")).unwrap();
        assert_eq!(pages.len(), 501);
        assert_eq!(std::fs::read_dir(root.join("assets")).unwrap().count(), 1);
        assert!(pages.iter().all(|p| {
            p.properties
                .pdf
                .as_ref()
                .unwrap()
                .preview_asset
                .as_ref()
                .is_some_and(|asset| !root.join("assets").join(asset).exists())
        }));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn encrypted_original_is_retained_and_password_is_not_persisted() {
        let root = std::env::temp_dir().join(format!("folio-locked-pdf-{}", Id::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut doc = source(1);
        doc.trailer.set(
            "ID",
            vec![
                Object::string_literal("folio-fixture-id"),
                Object::string_literal("folio-fixture-id"),
            ],
        );
        let encryption = lopdf::EncryptionState::try_from(lopdf::EncryptionVersion::V2 {
            document: &doc,
            owner_password: "owner",
            user_password: "secret",
            key_length: 128,
            permissions: lopdf::Permissions::all(),
        })
        .unwrap();
        doc.encrypt(&encryption).unwrap();
        doc.save(root.join("source.pdf")).unwrap();
        let bytes = std::fs::read(root.join("source.pdf")).unwrap();
        assert!(matches!(
            import(&root.join("source.pdf"), &root.join("assets")),
            Err(Error::PasswordRequired)
        ));
        let pages = import_with_password(
            &root.join("source.pdf"),
            &root.join("assets"),
            Some("secret"),
        )
        .unwrap();
        let working = &pages[0].properties.pdf.as_ref().unwrap().asset;
        assert!(working.ends_with("-unlocked.pdf"));
        assert!(
            !Document::load(root.join("assets").join(working))
                .unwrap()
                .is_encrypted()
        );
        let original = working.replace("-unlocked.pdf", ".pdf");
        assert_eq!(
            std::fs::read(root.join("assets").join(original)).unwrap(),
            bytes
        );
        assert!(!serde_json::to_string(&pages).unwrap().contains("secret"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
