//! The few facts zm-api needs from a detection model: the picture size it was
//! built for, the names of its classes and whether it finds outlines. ONNX files are protobuf, and they are
//! near the top level, so this walks the file and skips the weights instead of
//! reading them or loading an inference library.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelInfo {
    /// The side of the square picture the model takes. `None` when it takes
    /// any size, or isn't square.
    pub input_size: Option<u32>,
    /// Class names, by class id.
    pub class_names: Option<Vec<String>>,
    /// Whether it finds outlines the way YOLO-seg does, which is what zm-next's
    /// `detect_seg` reads: one output of boxes and one of mask prototypes.
    pub outlines: bool,
}

/// A name list or a tensor's type is far smaller; anything bigger is weights,
/// or a broken file.
const MAX_FIELD: u64 = 1 << 20;
const MAX_CLASSES: usize = 100_000;

/// What `path` says about itself. Unknown facts are `None`, as they are for a
/// file that isn't a model.
pub fn read(path: &Path) -> ModelInfo {
    let mut info = ModelInfo::default();
    if let Ok(file) = File::open(path) {
        if let Ok(len) = file.metadata().map(|m| m.len()) {
            // What was found before an error is still true.
            let _ = scan_model(&mut BufReader::new(file), len, &mut info);
        }
    }
    info
}

type Io<T> = std::io::Result<T>;

fn broken() -> std::io::Error {
    std::io::Error::from(std::io::ErrorKind::InvalidData)
}

fn varint(r: &mut impl Read) -> Io<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let mut byte = [0u8];
        r.read_exact(&mut byte)?;
        value |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(broken())
}

/// One protobuf field: its number, and its value or the length of what follows.
enum Field {
    Number(u64, u64),
    Bytes(u64, u64),
}

/// The next field before `end`, with the reader left at the start of its bytes.
fn field(r: &mut (impl Read + Seek), end: u64) -> Io<Option<Field>> {
    if r.stream_position()? >= end {
        return Ok(None);
    }
    let key = varint(r)?;
    let number = key >> 3;
    Ok(Some(match key & 7 {
        0 => Field::Number(number, varint(r)?),
        1 => {
            r.seek_relative(8)?;
            Field::Number(number, 0)
        }
        5 => {
            r.seek_relative(4)?;
            Field::Number(number, 0)
        }
        2 => {
            let len = varint(r)?;
            if len > end.saturating_sub(r.stream_position()?) {
                return Err(broken());
            }
            Field::Bytes(number, len)
        }
        _ => return Err(broken()),
    }))
}

fn bytes(r: &mut impl Read, len: u64) -> Io<Vec<u8>> {
    if len > MAX_FIELD {
        return Err(broken());
    }
    let mut out = vec![0; len as usize];
    r.read_exact(&mut out)?;
    Ok(out)
}

/// `ModelProto`: the graph is field 7, `metadata_props` 14.
fn scan_model(r: &mut (impl Read + Seek), end: u64, info: &mut ModelInfo) -> Io<()> {
    while let Some(f) = field(r, end)? {
        match f {
            Field::Bytes(7, len) => {
                let end = r.stream_position()? + len;
                scan_graph(r, end, info)?;
                r.seek(SeekFrom::Start(end))?;
            }
            Field::Bytes(14, len) if len <= MAX_FIELD => {
                let entry = bytes(r, len)?;
                if strings(&entry, 1).first().map(String::as_str) == Some("names") {
                    info.class_names = strings(&entry, 2).first().and_then(|v| parse_names(v));
                }
            }
            Field::Bytes(_, len) => {
                r.seek(SeekFrom::Current(len as i64))?;
            }
            Field::Number(..) => {}
        }
    }
    Ok(())
}

/// `GraphProto`: the first input (field 11) is the picture, the outputs are
/// field 12.
fn scan_graph(r: &mut (impl Read + Seek), end: u64, info: &mut ModelInfo) -> Io<()> {
    let mut picture = None;
    let mut outputs = Vec::new();
    while let Some(f) = field(r, end)? {
        match f {
            Field::Bytes(11, len) if picture.is_none() => {
                picture = Some(shape(&bytes(r, len)?));
                info.input_size = picture.as_deref().and_then(square_side);
            }
            Field::Bytes(12, len) => outputs.push(shape(&bytes(r, len)?).len()),
            Field::Bytes(_, len) => {
                r.seek(SeekFrom::Current(len as i64))?;
            }
            Field::Number(..) => {}
        }
    }
    info.outlines = matches!(outputs[..], [3, 4] | [4, 3]);
    Ok(())
}

/// Every length-delimited field `number` in a message held in memory.
fn messages(msg: &[u8], number: u64) -> Vec<Vec<u8>> {
    let mut r = std::io::Cursor::new(msg);
    let mut out = Vec::new();
    while let Ok(Some(f)) = field(&mut r, msg.len() as u64) {
        if let Field::Bytes(n, len) = f {
            let Ok(value) = bytes(&mut r, len) else {
                break;
            };
            if n == number {
                out.push(value);
            }
        }
    }
    out
}

fn strings(msg: &[u8], number: u64) -> Vec<String> {
    messages(msg, number)
        .into_iter()
        .filter_map(|b| String::from_utf8(b).ok())
        .collect()
}

/// The dimensions in a `ValueInfoProto`: type (2), tensor type (1), shape (2),
/// dimensions (1), value (1). `None` for one that isn't fixed.
fn shape(value_info: &[u8]) -> Vec<Option<u64>> {
    let shape = [2, 1, 2].iter().try_fold(value_info.to_vec(), |msg, n| {
        messages(&msg, *n).into_iter().next()
    });
    messages(&shape.unwrap_or_default(), 1)
        .iter()
        .map(|dim| {
            let mut r = std::io::Cursor::new(dim.as_slice());
            match field(&mut r, dim.len() as u64) {
                Ok(Some(Field::Number(1, v))) => Some(v),
                _ => None,
            }
        })
        .collect()
}

/// The side of a `[batch, 3, side, side]` input.
fn square_side(shape: &[Option<u64>]) -> Option<u32> {
    match shape {
        [_, _, Some(h), Some(w)] if h == w && *h > 0 => u32::try_from(*h).ok(),
        _ => None,
    }
}

/// The class names Ultralytics exports write: a Python dict of id to name,
/// `{0: 'person', 1: "driver's cab"}`. Ids must run from 0 without a gap, as a
/// class id is a place in the list.
fn parse_names(text: &str) -> Option<Vec<String>> {
    let mut rest = text.trim().strip_prefix('{')?.trim_start();
    let mut names = BTreeMap::new();
    while !rest.starts_with('}') {
        let (id, after) = rest.split_once(':')?;
        let id: usize = id.trim().trim_matches(['\'', '"']).parse().ok()?;
        let after = after.trim_start();
        let quote = after.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        let mut name = String::new();
        let mut chars = after[1..].char_indices();
        let end = loop {
            match chars.next()? {
                (_, '\\') => name.push(chars.next()?.1),
                (i, c) if c == quote => break i,
                (_, c) => name.push(c),
            }
        };
        names.insert(id, name);
        if names.len() > MAX_CLASSES {
            return None;
        }
        rest = after[1 + end + 1..].trim_start();
        rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
    }
    let gapless = names.keys().enumerate().all(|(i, id)| i == *id);
    (gapless && !names.is_empty()).then(|| names.into_values().collect())
}

/// Bytes of a model file with these facts, for tests that need one on disk.
#[cfg(test)]
pub(crate) fn fake_model(side: Option<u32>, names: Option<&str>) -> Vec<u8> {
    fake_model_with_outputs(side, names, &[3])
}

/// The same with outputs of these ranks.
#[cfg(test)]
pub(crate) fn fake_model_with_outputs(
    side: Option<u32>,
    names: Option<&str>,
    ranks: &[usize],
) -> Vec<u8> {
    fn varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while v >= 0x80 {
            out.push(v as u8 | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
        out
    }
    fn msg(number: u64, body: &[u8]) -> Vec<u8> {
        [
            varint(number << 3 | 2),
            varint(body.len() as u64),
            body.to_vec(),
        ]
        .concat()
    }
    let dim = |v: Option<u32>| match v {
        Some(v) => msg(1, &[vec![8], varint(u64::from(v))].concat()),
        None => msg(1, &msg(2, b"height")),
    };
    let value = |name: &[u8], dims: Vec<Vec<u8>>| {
        let tensor = [vec![8, 1], msg(2, &dims.concat())].concat();
        [msg(1, name), msg(2, &msg(1, &tensor))].concat()
    };
    let input = value(
        b"images",
        vec![dim(Some(1)), dim(Some(3)), dim(side), dim(side)],
    );
    let outputs: Vec<u8> = ranks
        .iter()
        .flat_map(|rank| msg(12, &value(b"output", vec![dim(Some(8)); *rank])))
        .collect();
    // Weights come before the inputs, and are bigger than anything read.
    let weights = msg(5, &vec![0xff; (MAX_FIELD + 10) as usize]);
    let graph = [weights, msg(2, b"g"), msg(11, &input), outputs].concat();
    let mut model = [vec![8, 9], msg(7, &graph)].concat();
    model.extend(msg(14, &[msg(1, b"stride"), msg(2, b"32")].concat()));
    if let Some(names) = names {
        model.extend(msg(
            14,
            &[msg(1, b"names"), msg(2, names.as_bytes())].concat(),
        ));
    }
    model
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(bytes: &[u8]) -> ModelInfo {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        read(file.path())
    }

    #[test]
    fn reads_the_input_size_and_the_class_names() {
        let model = fake_model(
            Some(640),
            Some(r#"{0: 'person', 1: "driver's cab", 2: 'it\'s'}"#),
        );
        let got = info(&model);
        assert_eq!(got.input_size, Some(640));
        assert_eq!(got.class_names.unwrap(), ["person", "driver's cab", "it's"]);
        // A model that takes any size has a named dimension there.
        assert_eq!(info(&fake_model(None, None)), ModelInfo::default());
    }

    #[test]
    fn a_model_that_finds_outlines_has_boxes_and_prototypes() {
        for (ranks, outlines) in [
            (&[3, 4][..], true),
            (&[4, 3], true),
            (&[3], false),
            (&[], false),
            (&[3, 3], false),
            // RF-DETR's: boxes, classes and masks. zm-next can't read those.
            (&[3, 3, 4], false),
        ] {
            let got = info(&fake_model_with_outputs(Some(640), None, ranks));
            assert_eq!(got.outlines, outlines, "{ranks:?}");
            assert_eq!(got.input_size, Some(640));
        }
    }

    #[test]
    fn a_broken_file_says_nothing() {
        let model = fake_model(Some(640), Some("{0: 'person'}"));
        for cut in [0, 1, 5, 40, model.len() - 3] {
            assert_eq!(info(&model[..cut]).class_names, None, "cut at {cut}");
        }
        assert_eq!(info(b"#!/bin/sh\nexit 0\n"), ModelInfo::default());
        assert_eq!(info(&[0xff; 64]), ModelInfo::default());
        for names in ["", "{}", "{0: 'a', 2: 'b'}", "{0: 'a", "['a']", "{x: 'a'}"] {
            assert_eq!(parse_names(names), None, "{names}");
        }
    }
}
