//! Compact binary SQLite encoding for ink strokes (`FLS2`/`FLS1`) and undo
//! commands (`FLC2`/`FLC1`), with transparent JSON fallback for legacy rows.
use crate::{Error, Result};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use folio_document::*;
use rusqlite::types::{ToSql, ToSqlOutput, Value, ValueRef};
use std::{cell::RefCell, sync::Arc};

const MAGIC_V1: &[u8; 4] = b"FLS1";
const MAGIC_V2: &[u8; 4] = b"FLS2";
const CMD_MAGIC_V1: &[u8; 4] = b"FLC1";
const CMD_MAGIC_V2: &[u8; 4] = b"FLC2";
const HEADER_MAGIC_V1: &[u8; 4] = b"FLH1";

const HDR_FLAG_HAS_INK_TEXT: u8 = 1 << 0;
const HDR_FLAG_HAS_GROUPS: u8 = 1 << 1;
const HDR_FLAG_HAS_TEXT: u8 = 1 << 2;

const FLAG_REFINEMENT_ENABLED: u8 = 1 << 0;
const FLAG_HAS_FRAGMENT: u8 = 1 << 1;
const FLAG_HAS_REFINED: u8 = 1 << 2;
const FLAG_DERIVED_PATH: u8 = 1 << 3;
const FLAG_DEFLATED: u8 = 1 << 4;

const CMD_FLAG_DEFLATED: u8 = 1 << 0;
pub(crate) const CMD_FLAG_HAS_ASSETS: u8 = 1 << 1;
const CHANGE_KIND_OBJECT: u8 = 0;
const CHANGE_KIND_JSON: u8 = 1;
const CHANGE_KIND_PAGE: u8 = 2;

const OBJ_MODE_BEFORE: u8 = 1 << 0;
const OBJ_MODE_AFTER: u8 = 1 << 1;
const OBJ_MODE_STROKE_DELTA: u8 = 1 << 2;

const OBJ_TAG_STROKE: u8 = 0;
const OBJ_TAG_JSON: u8 = 1;

pub(crate) enum EncodedObject {
    Blob(Vec<u8>),
    Json(String),
}

impl ToSql for EncodedObject {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        match self {
            Self::Blob(bytes) => Ok(ToSqlOutput::Borrowed(ValueRef::Blob(bytes))),
            Self::Json(text) => Ok(ToSqlOutput::Borrowed(ValueRef::Text(text.as_bytes()))),
        }
    }
}

thread_local! {
    static COMPRESSOR: RefCell<Compress> = RefCell::new(Compress::new(Compression::fast(), false));
    static DECOMPRESSOR: RefCell<Decompress> = RefCell::new(Decompress::new(false));
    static PATH_SCRATCH: RefCell<Vec<PathPoint>> = const { RefCell::new(Vec::new()) };
    static BODY_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static OUT_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn path_matches_derived(raw: &RawSamples, style: &PenStyle, path: &PathSamples) -> bool {
    PATH_SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        folio_ink::derive_path_into(raw, style, &mut buf);
        path.matches_slice(&buf)
    })
}

fn deflate_if_smaller(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < 256 {
        return None;
    }
    COMPRESSOR.with(|cell| {
        let mut comp = cell.borrow_mut();
        comp.reset();
        let max_out = raw.len().saturating_sub(8);
        let mut out = Vec::with_capacity(max_out);
        let status = comp
            .compress_vec(raw, &mut out, FlushCompress::Finish)
            .ok()?;
        (status == Status::StreamEnd && out.len() + 8 < raw.len()).then_some(out)
    })
}

fn inflate_bytes(compressed: &[u8]) -> Result<Vec<u8>> {
    DECOMPRESSOR.with(|cell| {
        let mut decomp = cell.borrow_mut();
        decomp.reset(false);
        let mut out = Vec::with_capacity(compressed.len().saturating_mul(2).max(256));
        let mut consumed = 0usize;
        loop {
            let before_in = decomp.total_in();
            let before_out = out.len();
            if out.capacity() == out.len() {
                out.reserve(out.len().max(256));
            }
            let status = decomp
                .decompress_vec(&compressed[consumed..], &mut out, FlushDecompress::None)
                .map_err(|_| Error::Invalid("Corrupt deflated binary record".into()))?;
            consumed += (decomp.total_in() - before_in) as usize;
            match status {
                Status::StreamEnd => return Ok(out),
                Status::Ok | Status::BufError => {
                    if consumed >= compressed.len() && out.len() == before_out {
                        return Err(Error::Invalid("Truncated deflated binary record".into()));
                    }
                }
            }
        }
    })
}

fn derive_path_from_raw(raw: &RawSamples, style: &PenStyle) -> PathSamples {
    PATH_SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        folio_ink::derive_path_into(raw, style, &mut buf);
        PathSamples::from_slice(&buf)
    })
}

fn write_stroke_header(out: &mut Vec<u8>, stroke: &InkStroke) {
    out.extend_from_slice(stroke.id.as_bytes());
    out.push(match stroke.style.tool {
        InkTool::Ballpoint => 0,
        InkTool::Fountain => 1,
        InkTool::Pencil => 2,
        InkTool::Marker => 3,
        InkTool::Highlighter => 4,
    });
    out.push(stroke.style.color.r);
    out.push(stroke.style.color.g);
    out.push(stroke.style.color.b);
    for value in [
        stroke.style.width,
        stroke.style.opacity,
        stroke.style.stabilization,
        stroke.style.pressure_gamma,
        stroke.transform.a,
        stroke.transform.b,
        stroke.transform.c,
        stroke.transform.d,
        stroke.transform.tx,
        stroke.transform.ty,
    ] {
        out.extend_from_slice(&value.to_bits().to_le_bytes());
    }
    out.extend_from_slice(&stroke.created_at.to_le_bytes());
}

fn read_stroke_header(data: &[u8], pos: &mut usize) -> Result<(Id, PenStyle, Transform, u64)> {
    let id_bytes: [u8; 16] = read_exact(data, pos, 16)?
        .try_into()
        .map_err(|_| Error::Invalid("Invalid stroke ID".into()))?;
    let id = Id::from_bytes(id_bytes);
    let header = read_exact(data, pos, 4)?;
    let tool = match header[0] {
        0 => InkTool::Ballpoint,
        1 => InkTool::Fountain,
        2 => InkTool::Pencil,
        3 => InkTool::Marker,
        4 => InkTool::Highlighter,
        _ => return Err(Error::Invalid("Invalid stroke tool tag".into())),
    };
    let color = Color {
        r: header[1],
        g: header[2],
        b: header[3],
    };
    let style = PenStyle {
        tool,
        color,
        width: read_f32(data, pos)?,
        opacity: read_f32(data, pos)?,
        stabilization: read_f32(data, pos)?,
        pressure_gamma: read_f32(data, pos)?,
    };
    let transform = Transform {
        a: read_f32(data, pos)?,
        b: read_f32(data, pos)?,
        c: read_f32(data, pos)?,
        d: read_f32(data, pos)?,
        tx: read_f32(data, pos)?,
        ty: read_f32(data, pos)?,
    };
    let created_at = read_u64(data, pos)?;
    Ok((id, style, transform, created_at))
}

fn encode_stroke_into(stroke: &InkStroke, allow_deflate: bool, out: &mut Vec<u8>) -> Result<()> {
    let raw_bytes = stroke.raw.as_bytes();
    let path_bytes = stroke.path.as_bytes();
    let fragment = stroke
        .fragment_path
        .as_deref()
        .map(PathSamples::from_slice);
    let refined = stroke.refined_path.as_deref().map(PathSamples::from_slice);

    // Omit `path` when it matches exact deterministic rebuild from `raw + style`.
    // Cuts stroke storage by ~55% losslessly without allocating a temporary PathSamples.
    let derived_path = stroke.raw.len() > 2
        && path_bytes.len() >= 64
        && fragment.is_none()
        && refined.is_none()
        && !stroke.refinement_enabled
        && path_matches_derived(&stroke.raw, &stroke.style, &stroke.path);

    let mut flags = 0_u8;
    if stroke.refinement_enabled {
        flags |= FLAG_REFINEMENT_ENABLED;
    }
    if fragment.is_some() {
        flags |= FLAG_HAS_FRAGMENT;
    }
    if refined.is_some() {
        flags |= FLAG_HAS_REFINED;
    }
    if derived_path {
        flags |= FLAG_DERIVED_PATH;
    }

    BODY_SCRATCH.with(|cell| -> Result<()> {
        let mut body = cell.borrow_mut();
        body.clear();
        let extra = fragment.as_ref().map_or(0, |f| 8 + f.byte_len())
            + refined.as_ref().map_or(0, |r| 8 + r.byte_len());
        let path_cap = if derived_path { 0 } else { 8 + path_bytes.len() };
        body.reserve(8 + raw_bytes.len() + path_cap + extra);
        write_bytes_chunk(&mut body, stroke.raw.len(), raw_bytes)?;
        if !derived_path {
            write_bytes_chunk(&mut body, stroke.path.len(), path_bytes)?;
        }
        if let Some(frag) = &fragment {
            write_bytes_chunk(&mut body, frag.len(), frag.as_bytes())?;
        }
        if let Some(refd) = &refined {
            write_bytes_chunk(&mut body, refd.len(), refd.as_bytes())?;
        }

        let compressed = if allow_deflate {
            deflate_if_smaller(&body)
        } else {
            None
        };
        let payload: &[u8] = if let Some(ref c) = compressed {
            flags |= FLAG_DEFLATED;
            c.as_slice()
        } else {
            body.as_slice()
        };

        out.clear();
        out.reserve(89 + payload.len());
        out.extend_from_slice(MAGIC_V2);
        write_stroke_header(out, stroke);
        out.push(flags);
        out.extend_from_slice(payload);
        Ok(())
    })
}

fn encode_stroke_inner(stroke: &InkStroke, allow_deflate: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    encode_stroke_into(stroke, allow_deflate, &mut out)?;
    Ok(out)
}

pub(crate) fn encode_object(object: &Object) -> Result<EncodedObject> {
    let Object::Stroke(stroke) = object else {
        return Ok(EncodedObject::Json(serde_json::to_string(object)?));
    };
    Ok(EncodedObject::Blob(encode_stroke_inner(stroke, true)?))
}

pub(crate) enum EncodedObjectRef<'a> {
    Blob(&'a [u8]),
    Json(&'a str),
}

impl ToSql for EncodedObjectRef<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        match self {
            Self::Blob(bytes) => Ok(ToSqlOutput::Borrowed(ValueRef::Blob(bytes))),
            Self::Json(text) => Ok(ToSqlOutput::Borrowed(ValueRef::Text(text.as_bytes()))),
        }
    }
}

/// Zero-allocation stroke encoding reusing a thread-local output buffer for bulk SQLite saves.
pub(crate) fn encode_object_with<R>(
    object: &Object,
    f: impl FnOnce(EncodedObjectRef<'_>) -> Result<R>,
) -> Result<R> {
    let Object::Stroke(stroke) = object else {
        let json = serde_json::to_string(object)?;
        return f(EncodedObjectRef::Json(&json));
    };
    OUT_SCRATCH.with(|cell| {
        let mut out = cell.borrow_mut();
        encode_stroke_into(stroke, true, &mut out)?;
        f(EncodedObjectRef::Blob(&out))
    })
}

/// Compact binary encoding (`FLH1`) for `pages.header` on ink-heavy pages (`order.len() >= 32`):
/// raw 16-byte UUIDs for `order` instead of 39-byte JSON strings (~2.4x smaller and much faster).
/// Small pages stay JSON for transparent human/SQLite inspectability.
pub(crate) fn encode_page_header(header: &crate::PageHeader) -> Result<EncodedObject> {
    if header.order.len() < 32 {
        return Ok(EncodedObject::Json(serde_json::to_string(header)?));
    }
    let props = serde_json::to_vec(&header.properties)?;
    let props_len = u32::try_from(props.len())
        .map_err(|_| Error::Invalid("Page header properties overflow".into()))?;
    let order_len = u32::try_from(header.order.len())
        .map_err(|_| Error::Invalid("Page header order overflow".into()))?;
    let pos = u32::try_from(header.position)
        .map_err(|_| Error::Invalid("Page position overflow".into()))?;
    let mut flags = 0_u8;
    if !header.ink_text.is_empty() {
        flags |= HDR_FLAG_HAS_INK_TEXT;
    }
    if !header.groups.is_empty() {
        flags |= HDR_FLAG_HAS_GROUPS;
    }
    if !header.text.is_empty() {
        flags |= HDR_FLAG_HAS_TEXT;
    }
    let mut out = Vec::with_capacity(4 + 16 + 4 + 8 + 1 + 4 + props.len() + 4 + header.order.len() * 16);
    out.extend_from_slice(HEADER_MAGIC_V1);
    out.extend_from_slice(header.id.as_bytes());
    out.extend_from_slice(&pos.to_le_bytes());
    out.extend_from_slice(&header.revision.to_le_bytes());
    out.push(flags);
    out.extend_from_slice(&props_len.to_le_bytes());
    out.extend_from_slice(&props);
    out.extend_from_slice(&order_len.to_le_bytes());
    for id in &header.order {
        out.extend_from_slice(id.as_bytes());
    }
    if flags & HDR_FLAG_HAS_INK_TEXT != 0 {
        let bytes = serde_json::to_vec(&header.ink_text)?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| Error::Invalid("Page ink_text overflow".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&bytes);
    }
    if flags & HDR_FLAG_HAS_GROUPS != 0 {
        let bytes = serde_json::to_vec(&header.groups)?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| Error::Invalid("Page groups overflow".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&bytes);
    }
    if flags & HDR_FLAG_HAS_TEXT != 0 {
        let bytes = header.text.as_bytes();
        let len = u32::try_from(bytes.len())
            .map_err(|_| Error::Invalid("Page text overflow".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
    }
    Ok(EncodedObject::Blob(out))
}

pub(crate) fn decode_page_header_ref(value: ValueRef<'_>) -> Result<crate::PageHeader> {
    match value {
        ValueRef::Text(bytes) => Ok(serde_json::from_slice(bytes)?),
        ValueRef::Blob(data) => decode_page_header_blob(data),
        other => Err(Error::Invalid(format!(
            "Unsupported page header record type: {:?}",
            other.data_type()
        ))),
    }
}

fn decode_page_header_blob(data: &[u8]) -> Result<crate::PageHeader> {
    let mut pos = 0;
    let magic = read_exact(data, &mut pos, 4)?;
    if magic != HEADER_MAGIC_V1 {
        return Err(Error::Invalid("Unknown binary page header".into()));
    }
    let id_bytes: [u8; 16] = read_exact(data, &mut pos, 16)?
        .try_into()
        .map_err(|_| Error::Invalid("Invalid page ID".into()))?;
    let id = Id::from_bytes(id_bytes);
    let position = read_u32(data, &mut pos)? as usize;
    let revision = read_u64(data, &mut pos)?;
    let flags = read_exact(data, &mut pos, 1)?[0];
    if flags & !(HDR_FLAG_HAS_INK_TEXT | HDR_FLAG_HAS_GROUPS | HDR_FLAG_HAS_TEXT) != 0 {
        return Err(Error::Invalid("Unknown page header flags".into()));
    }
    let props_len = read_u32(data, &mut pos)? as usize;
    let props_bytes = read_exact(data, &mut pos, props_len)?;
    let properties: PageProperties = serde_json::from_slice(props_bytes)?;
    let order_len = read_u32(data, &mut pos)? as usize;
    let order_bytes = read_exact(
        data,
        &mut pos,
        order_len
            .checked_mul(16)
            .ok_or_else(|| Error::Invalid("Page order length overflow".into()))?,
    )?;
    let mut order = Vec::with_capacity(order_len);
    for chunk in order_bytes.chunks_exact(16) {
        order.push(Id::from_bytes(chunk.try_into().unwrap()));
    }
    let ink_text = if flags & HDR_FLAG_HAS_INK_TEXT != 0 {
        let len = read_u32(data, &mut pos)? as usize;
        serde_json::from_slice(read_exact(data, &mut pos, len)?)?
    } else {
        Vec::new()
    };
    let groups = if flags & HDR_FLAG_HAS_GROUPS != 0 {
        let len = read_u32(data, &mut pos)? as usize;
        serde_json::from_slice(read_exact(data, &mut pos, len)?)?
    } else {
        Vec::new()
    };
    let text = if flags & HDR_FLAG_HAS_TEXT != 0 {
        let len = read_u32(data, &mut pos)? as usize;
        std::str::from_utf8(read_exact(data, &mut pos, len)?)
            .map_err(|_| Error::Invalid("Invalid UTF-8 in page header text".into()))?
            .to_owned()
    } else {
        String::new()
    };
    if pos != data.len() {
        return Err(Error::Invalid("Trailing bytes in binary page header".into()));
    }
    Ok(crate::PageHeader {
        ink_text,
        id,
        properties,
        position,
        revision,
        order,
        groups,
        text,
    })
}

fn write_bytes_chunk(out: &mut Vec<u8>, count: usize, bytes: &[u8]) -> Result<()> {
    let count =
        u32::try_from(count).map_err(|_| Error::Invalid("Stroke sample count overflow".into()))?;
    let len = u32::try_from(bytes.len())
        .map_err(|_| Error::Invalid("Stroke encoded byte length overflow".into()))?;
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

pub(crate) fn decode_object_ref(value: ValueRef<'_>) -> Result<Object> {
    match value {
        ValueRef::Text(bytes) => Ok(serde_json::from_slice(bytes)?),
        ValueRef::Blob(bytes) => decode_stroke_blob(bytes),
        other => Err(Error::Invalid(format!(
            "Unsupported object record type: {:?}",
            other.data_type()
        ))),
    }
}

pub(crate) fn decode_object_value(value: Value) -> Result<Object> {
    match value {
        Value::Text(text) => Ok(serde_json::from_str(&text)?),
        Value::Blob(bytes) => decode_stroke_blob(&bytes),
        other => Err(Error::Invalid(format!(
            "Unsupported object record type: {:?}",
            other.data_type()
        ))),
    }
}

fn read_exact<'a>(data: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| Error::Invalid("Corrupt binary stroke record".into()))?;
    let slice = data
        .get(*pos..end)
        .ok_or_else(|| Error::Invalid("Truncated binary stroke record".into()))?;
    *pos = end;
    Ok(slice)
}

fn read_u32(data: &[u8], pos: &mut usize) -> Result<u32> {
    let b = read_exact(data, pos, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_f32(data: &[u8], pos: &mut usize) -> Result<f32> {
    Ok(f32::from_bits(read_u32(data, pos)?))
}

fn read_u64(data: &[u8], pos: &mut usize) -> Result<u64> {
    let b = read_exact(data, pos, 8)?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn decode_stroke_blob(data: &[u8]) -> Result<Object> {
    let mut pos = 0;
    let magic = read_exact(data, &mut pos, 4)?;
    let is_v2 = if magic == MAGIC_V2 {
        true
    } else if magic == MAGIC_V1 {
        false
    } else {
        return Err(Error::Invalid("Unknown binary object header".into()));
    };
    let (id, style, transform, created_at) = read_stroke_header(data, &mut pos)?;
    let flags = read_exact(data, &mut pos, 1)?[0];
    let allowed = if is_v2 {
        FLAG_REFINEMENT_ENABLED
            | FLAG_HAS_FRAGMENT
            | FLAG_HAS_REFINED
            | FLAG_DERIVED_PATH
            | FLAG_DEFLATED
    } else {
        FLAG_REFINEMENT_ENABLED | FLAG_HAS_FRAGMENT | FLAG_HAS_REFINED
    };
    if flags & !allowed != 0 {
        return Err(Error::Invalid("Unknown stroke binary flags".into()));
    }

    let inflated;
    let (body, mut bpos): (&[u8], usize) = if flags & FLAG_DEFLATED != 0 {
        inflated = inflate_bytes(&data[pos..])?;
        (&inflated, 0)
    } else {
        (data, pos)
    };

    let raw_len = read_u32(body, &mut bpos)?;
    let raw_byte_len = read_u32(body, &mut bpos)? as usize;
    let raw_bytes = read_exact(body, &mut bpos, raw_byte_len)?;
    let raw = RawSamples::from_encoded(raw_len, raw_bytes)
        .ok_or_else(|| Error::Invalid("Corrupt binary raw stroke samples".into()))?;

    let path = if flags & FLAG_DERIVED_PATH != 0 {
        derive_path_from_raw(&raw, &style)
    } else {
        let path_len = read_u32(body, &mut bpos)?;
        let path_byte_len = read_u32(body, &mut bpos)? as usize;
        let path_bytes = read_exact(body, &mut bpos, path_byte_len)?;
        PathSamples::from_encoded(path_len, path_bytes)
            .ok_or_else(|| Error::Invalid("Corrupt binary stroke path samples".into()))?
    };

    let fragment_path = if flags & FLAG_HAS_FRAGMENT != 0 {
        let len = read_u32(body, &mut bpos)?;
        let byte_len = read_u32(body, &mut bpos)? as usize;
        let bytes = read_exact(body, &mut bpos, byte_len)?;
        Some(
            PathSamples::from_encoded(len, bytes)
                .ok_or_else(|| Error::Invalid("Corrupt binary fragment path".into()))?
                .to_vec(),
        )
    } else {
        None
    };

    let refined_path = if flags & FLAG_HAS_REFINED != 0 {
        let len = read_u32(body, &mut bpos)?;
        let byte_len = read_u32(body, &mut bpos)? as usize;
        let bytes = read_exact(body, &mut bpos, byte_len)?;
        Some(
            PathSamples::from_encoded(len, bytes)
                .ok_or_else(|| Error::Invalid("Corrupt binary refined path".into()))?
                .to_vec(),
        )
    } else {
        None
    };

    if bpos != body.len() {
        return Err(Error::Invalid("Trailing bytes in binary stroke record".into()));
    }

    Ok(Object::Stroke(InkStroke {
        id,
        raw: Arc::new(raw),
        path: Arc::new(path),
        style,
        transform,
        created_at,
        fragment_path,
        refined_path,
        refinement_enabled: flags & FLAG_REFINEMENT_ENABLED != 0,
    }))
}

fn write_tagged_object(out: &mut Vec<u8>, object: &Object) -> Result<()> {
    match object {
        Object::Stroke(stroke) => {
            out.push(OBJ_TAG_STROKE);
            let blob = encode_stroke_inner(stroke, false)?;
            let len = u32::try_from(blob.len())
                .map_err(|_| Error::Invalid("Binary history object length overflow".into()))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&blob);
        }
        other => {
            out.push(OBJ_TAG_JSON);
            let json = serde_json::to_vec(other)?;
            let len = u32::try_from(json.len())
                .map_err(|_| Error::Invalid("Binary history JSON object length overflow".into()))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&json);
        }
    }
    Ok(())
}

fn read_tagged_object(data: &[u8], pos: &mut usize) -> Result<Object> {
    let tag = read_exact(data, pos, 1)?[0];
    let len = read_u32(data, pos)? as usize;
    let payload = read_exact(data, pos, len)?;
    match tag {
        OBJ_TAG_STROKE => decode_stroke_blob(payload),
        OBJ_TAG_JSON => Ok(serde_json::from_slice(payload)?),
        _ => Err(Error::Invalid("Unknown binary history object tag".into())),
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CompactPageMeta {
    id: Id,
    properties: PageProperties,
    revision: u64,
    order: Vec<Id>,
    groups: Vec<InkGroup>,
    ink_text: Vec<InkText>,
}

fn write_compact_page(out: &mut Vec<u8>, page: &Page) -> Result<()> {
    let meta = CompactPageMeta {
        id: page.id,
        properties: page.properties.clone(),
        revision: page.revision,
        order: page.order.clone(),
        groups: page.groups.clone(),
        ink_text: page.ink_text.clone(),
    };
    let meta_bytes = serde_json::to_vec(&meta)?;
    let meta_len = u32::try_from(meta_bytes.len())
        .map_err(|_| Error::Invalid("Page metadata length overflow".into()))?;
    out.extend_from_slice(&meta_len.to_le_bytes());
    out.extend_from_slice(&meta_bytes);
    let obj_count = u32::try_from(page.objects.len())
        .map_err(|_| Error::Invalid("Page object count overflow".into()))?;
    out.extend_from_slice(&obj_count.to_le_bytes());
    for object in page.objects.values() {
        write_tagged_object(out, object)?;
    }
    Ok(())
}

fn read_compact_page(data: &[u8], pos: &mut usize) -> Result<Page> {
    let meta_len = read_u32(data, pos)? as usize;
    let meta: CompactPageMeta = serde_json::from_slice(read_exact(data, pos, meta_len)?)?;
    let obj_count = read_u32(data, pos)? as usize;
    let mut objects = std::collections::BTreeMap::new();
    for _ in 0..obj_count {
        let object = read_tagged_object(data, pos)?;
        objects.insert(object.id(), Arc::new(object));
    }
    Ok(Page {
        id: meta.id,
        properties: meta.properties,
        objects,
        order: meta.order,
        groups: meta.groups,
        ink_text: meta.ink_text,
        revision: meta.revision,
    })
}

fn strokes_share_geometry(a: &InkStroke, b: &InkStroke) -> bool {
    (Arc::ptr_eq(&a.raw, &b.raw)
        || (a.raw.len() == b.raw.len() && a.raw.as_bytes() == b.raw.as_bytes()))
        && (Arc::ptr_eq(&a.path, &b.path)
            || (a.path.len() == b.path.len() && a.path.as_bytes() == b.path.as_bytes()))
        && a.fragment_path == b.fragment_path
        && a.refined_path == b.refined_path
}

fn page_has_assets(page: &Page) -> bool {
    page.properties.pdf.is_some()
        || page
            .objects
            .values()
            .any(|o| matches!(o.as_ref(), Object::Image(_)))
}

fn command_has_assets(command: &Command) -> bool {
    command.changes.iter().any(|change| match change {
        Change::Object { before, after, .. } => before
            .iter()
            .chain(after.iter())
            .any(|o| matches!(o.as_ref(), Object::Image(_))),
        Change::Page { before, after, .. } => before
            .iter()
            .chain(after.iter())
            .any(page_has_assets),
        Change::Properties { before, after, .. } => before.pdf.is_some() || after.pdf.is_some(),
        _ => false,
    })
}

pub(crate) fn blob_may_have_assets(blob: &[u8]) -> bool {
    blob.len() >= 5 && &blob[..4] == CMD_MAGIC_V2 && (blob[4] & CMD_FLAG_HAS_ASSETS) != 0
}

pub(crate) fn encode_command(command: &Command) -> Result<EncodedObject> {
    let mut body = Vec::with_capacity(16 + command.label.len() + command.changes.len() * 64);
    let label_bytes = command.label.as_bytes();
    let label_len = u32::try_from(label_bytes.len())
        .map_err(|_| Error::Invalid("Binary history label length overflow".into()))?;
    let change_count = u32::try_from(command.changes.len())
        .map_err(|_| Error::Invalid("Binary history change count overflow".into()))?;
    body.extend_from_slice(&label_len.to_le_bytes());
    body.extend_from_slice(label_bytes);
    body.extend_from_slice(&change_count.to_le_bytes());
    for change in &command.changes {
        match change {
            Change::Object {
                page,
                id,
                before,
                after,
                index,
            } => {
                body.push(CHANGE_KIND_OBJECT);
                body.extend_from_slice(page.as_bytes());
                body.extend_from_slice(id.as_bytes());
                body.extend_from_slice(&(*index as u64).to_le_bytes());
                if let (Some(b), Some(a)) = (before.as_deref(), after.as_deref())
                    && let (Object::Stroke(bs), Object::Stroke(as_)) = (b, a)
                    && strokes_share_geometry(bs, as_)
                {
                    body.push(OBJ_MODE_BEFORE | OBJ_MODE_AFTER | OBJ_MODE_STROKE_DELTA);
                    let blob = encode_stroke_inner(bs, false)?;
                    let blob_len = u32::try_from(blob.len()).map_err(|_| {
                        Error::Invalid("Binary history object length overflow".into())
                    })?;
                    body.extend_from_slice(&blob_len.to_le_bytes());
                    body.extend_from_slice(&blob);
                    write_stroke_header(&mut body, as_);
                    body.push(u8::from(as_.refinement_enabled));
                    continue;
                }
                let mut mode = 0_u8;
                if before.is_some() {
                    mode |= OBJ_MODE_BEFORE;
                }
                if after.is_some() {
                    mode |= OBJ_MODE_AFTER;
                }
                body.push(mode);
                if let Some(b) = before.as_deref() {
                    write_tagged_object(&mut body, b)?;
                }
                if let Some(a) = after.as_deref() {
                    write_tagged_object(&mut body, a)?;
                }
            }
            Change::Page {
                index,
                before,
                after,
            } => {
                body.push(CHANGE_KIND_PAGE);
                body.extend_from_slice(&(*index as u64).to_le_bytes());
                let mut mask = 0_u8;
                if before.is_some() {
                    mask |= 1;
                }
                if after.is_some() {
                    mask |= 2;
                }
                body.push(mask);
                if let Some(p) = before {
                    write_compact_page(&mut body, p)?;
                }
                if let Some(p) = after {
                    write_compact_page(&mut body, p)?;
                }
            }
            other => {
                body.push(CHANGE_KIND_JSON);
                let json = serde_json::to_vec(other)?;
                let len = u32::try_from(json.len())
                    .map_err(|_| Error::Invalid("Binary history change length overflow".into()))?;
                body.extend_from_slice(&len.to_le_bytes());
                body.extend_from_slice(&json);
            }
        }
    }

    let mut flags = if command_has_assets(command) {
        CMD_FLAG_HAS_ASSETS
    } else {
        0
    };
    let payload = if let Some(compressed) = deflate_if_smaller(&body) {
        flags |= CMD_FLAG_DEFLATED;
        compressed
    } else {
        body
    };
    let mut out = Vec::with_capacity(5 + payload.len());
    out.extend_from_slice(CMD_MAGIC_V2);
    out.push(flags);
    out.extend_from_slice(&payload);
    Ok(EncodedObject::Blob(out))
}

pub(crate) fn decode_command_ref(value: ValueRef<'_>) -> Result<Command> {
    match value {
        ValueRef::Text(bytes) => Ok(serde_json::from_slice(bytes)?),
        ValueRef::Blob(bytes) => decode_command_blob(bytes),
        other => Err(Error::Invalid(format!(
            "Unsupported history record type: {:?}",
            other.data_type()
        ))),
    }
}

fn decode_command_blob(data: &[u8]) -> Result<Command> {
    let mut pos = 0;
    let magic = read_exact(data, &mut pos, 4)?;
    if magic == CMD_MAGIC_V2 {
        return decode_command_v2(&data[pos..]);
    }
    if magic != CMD_MAGIC_V1 {
        return Err(Error::Invalid("Unknown binary history header".into()));
    }
    let label_len = read_u32(data, &mut pos)? as usize;
    let label_bytes = read_exact(data, &mut pos, label_len)?;
    let label = std::str::from_utf8(label_bytes)
        .map_err(|_| Error::Invalid("Invalid UTF-8 in binary history label".into()))?
        .to_owned();
    let count = read_u32(data, &mut pos)? as usize;
    let mut changes = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let page = Id::from_bytes(
            read_exact(data, &mut pos, 16)?
                .try_into()
                .map_err(|_| Error::Invalid("Invalid history page ID".into()))?,
        );
        let id = Id::from_bytes(
            read_exact(data, &mut pos, 16)?
                .try_into()
                .map_err(|_| Error::Invalid("Invalid history object ID".into()))?,
        );
        let index = usize::try_from(read_u64(data, &mut pos)?)
            .map_err(|_| Error::Invalid("Binary history index overflow".into()))?;
        let present = read_exact(data, &mut pos, 1)?[0];
        if present & !3 != 0 {
            return Err(Error::Invalid("Invalid binary history presence mask".into()));
        }
        let before = if present & 1 != 0 {
            let len = read_u32(data, &mut pos)? as usize;
            let blob = read_exact(data, &mut pos, len)?;
            Some(Arc::new(decode_stroke_blob(blob)?))
        } else {
            None
        };
        let after = if present & 2 != 0 {
            let len = read_u32(data, &mut pos)? as usize;
            let blob = read_exact(data, &mut pos, len)?;
            Some(Arc::new(decode_stroke_blob(blob)?))
        } else {
            None
        };
        changes.push(Change::Object {
            page,
            id,
            before,
            after,
            index,
        });
    }
    if pos != data.len() {
        return Err(Error::Invalid(
            "Trailing bytes in binary history record".into(),
        ));
    }
    Ok(Command { label, changes })
}

fn decode_command_v2(rest: &[u8]) -> Result<Command> {
    let mut rpos = 0;
    let flags = read_exact(rest, &mut rpos, 1)?[0];
    if flags & !(CMD_FLAG_DEFLATED | CMD_FLAG_HAS_ASSETS) != 0 {
        return Err(Error::Invalid("Unknown binary history v2 flags".into()));
    }
    let inflated;
    let (data, mut pos): (&[u8], usize) = if flags & CMD_FLAG_DEFLATED != 0 {
        inflated = inflate_bytes(&rest[rpos..])?;
        (&inflated, 0)
    } else {
        (rest, rpos)
    };
    let label_len = read_u32(data, &mut pos)? as usize;
    let label_bytes = read_exact(data, &mut pos, label_len)?;
    let label = std::str::from_utf8(label_bytes)
        .map_err(|_| Error::Invalid("Invalid UTF-8 in binary history label".into()))?
        .to_owned();
    let count = read_u32(data, &mut pos)? as usize;
    let mut changes = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let kind = read_exact(data, &mut pos, 1)?[0];
        match kind {
            CHANGE_KIND_OBJECT => {
                let page = Id::from_bytes(
                    read_exact(data, &mut pos, 16)?
                        .try_into()
                        .map_err(|_| Error::Invalid("Invalid history page ID".into()))?,
                );
                let id = Id::from_bytes(
                    read_exact(data, &mut pos, 16)?
                        .try_into()
                        .map_err(|_| Error::Invalid("Invalid history object ID".into()))?,
                );
                let index = usize::try_from(read_u64(data, &mut pos)?)
                    .map_err(|_| Error::Invalid("Binary history index overflow".into()))?;
                let mode = read_exact(data, &mut pos, 1)?[0];
                if mode & !(OBJ_MODE_BEFORE | OBJ_MODE_AFTER | OBJ_MODE_STROKE_DELTA) != 0 {
                    return Err(Error::Invalid("Invalid binary history object mode".into()));
                }
                if mode & OBJ_MODE_STROKE_DELTA != 0 {
                    let len = read_u32(data, &mut pos)? as usize;
                    let blob = read_exact(data, &mut pos, len)?;
                    let Object::Stroke(before_stroke) = decode_stroke_blob(blob)? else {
                        return Err(Error::Invalid("Expected stroke in delta history record".into()));
                    };
                    let (aid, astyle, atransform, acreated) = read_stroke_header(data, &mut pos)?;
                    let arefined = read_exact(data, &mut pos, 1)?[0] != 0;
                    let after_stroke = InkStroke {
                        id: aid,
                        raw: Arc::clone(&before_stroke.raw),
                        path: Arc::clone(&before_stroke.path),
                        style: astyle,
                        transform: atransform,
                        created_at: acreated,
                        fragment_path: before_stroke.fragment_path.clone(),
                        refined_path: before_stroke.refined_path.clone(),
                        refinement_enabled: arefined,
                    };
                    changes.push(Change::Object {
                        page,
                        id,
                        before: Some(Arc::new(Object::Stroke(before_stroke))),
                        after: Some(Arc::new(Object::Stroke(after_stroke))),
                        index,
                    });
                } else {
                    let before = if mode & OBJ_MODE_BEFORE != 0 {
                        Some(Arc::new(read_tagged_object(data, &mut pos)?))
                    } else {
                        None
                    };
                    let after = if mode & OBJ_MODE_AFTER != 0 {
                        Some(Arc::new(read_tagged_object(data, &mut pos)?))
                    } else {
                        None
                    };
                    changes.push(Change::Object {
                        page,
                        id,
                        before,
                        after,
                        index,
                    });
                }
            }
            CHANGE_KIND_PAGE => {
                let index = usize::try_from(read_u64(data, &mut pos)?)
                    .map_err(|_| Error::Invalid("Binary history page index overflow".into()))?;
                let mask = read_exact(data, &mut pos, 1)?[0];
                if mask & !3 != 0 {
                    return Err(Error::Invalid("Invalid binary history page mask".into()));
                }
                let before = if mask & 1 != 0 {
                    Some(read_compact_page(data, &mut pos)?)
                } else {
                    None
                };
                let after = if mask & 2 != 0 {
                    Some(read_compact_page(data, &mut pos)?)
                } else {
                    None
                };
                changes.push(Change::Page {
                    index,
                    before,
                    after,
                });
            }
            CHANGE_KIND_JSON => {
                let len = read_u32(data, &mut pos)? as usize;
                let json = read_exact(data, &mut pos, len)?;
                changes.push(serde_json::from_slice(json)?);
            }
            _ => return Err(Error::Invalid("Unknown binary history change kind".into())),
        }
    }
    if pos != data.len() {
        return Err(Error::Invalid(
            "Trailing bytes in binary history v2 record".into(),
        ));
    }
    Ok(Command { label, changes })
}
