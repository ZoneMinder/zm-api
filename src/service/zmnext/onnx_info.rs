//! The few facts zm-api needs from a model: what kind it is, the picture size it
//! was built for, the names of its classes, whether it finds outlines and its
//! licence. ONNX files are protobuf, and these are near the top level, so this
//! walks the file and skips the weights instead of reading them or loading an
//! inference library.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::migration::upstream::zm_1_39_17::COCO;

/// A sound model that names AudioSet's sounds. They include silence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sound {
    /// CED, in the form its authors publish: it takes the sound itself.
    Ced,
    Other,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelInfo {
    /// How to read a detector's output, by zm-next's name for it (its
    /// `model_format`). `None` when it isn't a detector zm-next can tell.
    pub format: Option<&'static str>,
    pub sound: Option<Sound>,
    /// An SPDX name, when the file or its maker's name for it says.
    pub license: Option<String>,
    /// The side of the square picture the model takes. `None` when it takes
    /// any size, or isn't square.
    pub input_size: Option<u32>,
    /// Class names, by class id.
    pub class_names: Option<Vec<String>>,
    /// Whether it is a detector zm-next's download script fetches, by its name and
    /// what is in it. Those find COCO's 80 classes, and their files don't say so.
    pub coco: bool,
    /// Whether it finds outlines the way YOLO-seg does, which is what zm-next's
    /// `detect_seg` reads: one output of boxes and one of mask prototypes.
    pub outlines: bool,
}

impl ModelInfo {
    /// The names of its classes, by class id, where they are certain.
    pub fn known_classes(&self) -> Option<Vec<String>> {
        let coco = || self.coco.then(|| COCO.map(str::to_string).to_vec());
        self.class_names.clone().or_else(coco)
    }

    /// What a stage gets with this model unless a person chose something else.
    /// Confidence means something different in each family: at zm-next's default
    /// of 0.25, D-FINE and RF-DETR report people who aren't there. The numbers
    /// are from "Detector models" in zm-next's `docs/Performance.md`.
    pub fn settings(&self) -> Map<String, Value> {
        let mut out = Map::new();
        if self.sound == Some(Sound::Ced) {
            out.insert("window_sec".into(), json!(2));
            out.insert("hop_sec".into(), json!(1));
        }
        if let Some(side) = self.input_size {
            out.insert("input_size".into(), json!(side));
        }
        let Some(format) = self.format else {
            return out;
        };
        let confidence = match format {
            "d_fine" => Some(0.5),
            "rf_detr" => Some(0.4),
            // The small ones are less sure of what is there.
            "yolox" if self.input_size.is_some_and(|side| side < 640) => Some(0.5),
            "yolox" => Some(0.25),
            _ => None,
        };
        if let Some(confidence) = confidence {
            out.insert("conf_threshold".into(), json!(confidence));
        }
        out.insert("model_format".into(), json!(format));
        out
    }
}

/// Models whose files don't give a licence: the name zm-next's download scripts
/// give them (`fetch_detectors.sh`, `fetch_ced.py`), or Ultralytics does, and
/// what they have to be.
const NAMED: &[(&str, &str, &str)] = &[
    ("d_fine_n", "d_fine", "Apache-2.0"),
    ("d_fine_s", "d_fine", "Apache-2.0"),
    ("yolox_tiny", "yolox", "Apache-2.0"),
    ("yolox_s", "yolox", "Apache-2.0"),
    ("yolo26n", "nms_free", "AGPL-3.0"),
    ("ced-mini", "ced", "Apache-2.0"),
    ("ced-tiny", "ced", "Apache-2.0"),
];

/// The RF-DETR sizes that are Apache-2.0. The larger ones have another licence.
const RF_DETR_APACHE: &[&str] = &[
    "rfdetr-nano",
    "rfdetr-small",
    "rfdetr-medium",
    "rfdetr-base",
    "rfdetr-large",
];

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
    let is = info.format.or(match info.sound {
        Some(Sound::Ced) => Some("ced"),
        _ => None,
    });
    let stem = path.file_stem().and_then(|stem| stem.to_str());
    let named = NAMED
        .iter()
        .find(|(name, kind, _)| Some(*name) == stem && Some(*kind) == is);
    if let Some((_, kind, license)) = named {
        info.license.get_or_insert_with(|| license.to_string());
        info.coco = info.class_names.is_none() && matches!(*kind, "d_fine" | "yolox");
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
                let (inputs, outputs) = graph_tensors(r, end)?;
                info.input_size = inputs.iter().find_map(Tensor::square);
                info.format = detector_format(&inputs, &outputs);
                info.sound = sound_model(&inputs, &outputs);
                info.outlines = finds_outlines(&outputs);
                r.seek(SeekFrom::Start(end))?;
            }
            Field::Bytes(14, len) if len <= MAX_FIELD => {
                let entry = bytes(r, len)?;
                let value = strings(&entry, 2).into_iter().next().unwrap_or_default();
                match strings(&entry, 1).first().map(String::as_str) {
                    Some("names") => info.class_names = parse_names(&value),
                    // Ultralytics': "AGPL-3.0 License (https://...)".
                    Some("license") => {
                        info.license = value.split_whitespace().next().map(str::to_string);
                    }
                    Some("rfdetr_inference") => {
                        let about: Value = serde_json::from_str(&value).unwrap_or_default();
                        let size = about["variant"].as_str().unwrap_or_default();
                        if RF_DETR_APACHE.contains(&size) {
                            info.license = Some("Apache-2.0".into());
                        }
                    }
                    _ => {}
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

const FLOAT: u64 = 1;
const INT64: u64 = 7;

/// One input or output of a model.
#[derive(Debug, Default)]
struct Tensor {
    name: String,
    /// `TensorProto.DataType`.
    kind: u64,
    /// `None` for a size the file leaves open.
    shape: Vec<Option<u64>>,
}

impl Tensor {
    /// From its `ValueInfoProto`: name (1), type (2), tensor type (1), element
    /// type (1) and shape (2), dimensions (1), value (1).
    fn parse(value_info: &[u8]) -> Self {
        let first = |msg: &[u8], number| messages(msg, number).into_iter().next();
        let tensor = first(value_info, 2)
            .and_then(|ty| first(&ty, 1))
            .unwrap_or_default();
        let dims = first(&tensor, 2).map(|shape| messages(&shape, 1));
        Self {
            name: strings(value_info, 1)
                .into_iter()
                .next()
                .unwrap_or_default(),
            kind: number(&tensor, 1).unwrap_or(0),
            shape: dims
                .unwrap_or_default()
                .iter()
                .map(|dim| number(dim, 1).filter(|v| *v > 0))
                .collect(),
        }
    }

    fn is(&self, kind: u64, rank: usize) -> bool {
        self.kind == kind && self.shape.len() == rank
    }

    /// Whether its last size is `n`, or the file doesn't say.
    fn may_end_in(&self, n: u64) -> bool {
        self.shape.last().is_some_and(|v| v.is_none_or(|v| v == n))
    }

    /// The side, for a `[batch, 3, side, side]` picture.
    fn square(&self) -> Option<u32> {
        match self.shape[..] {
            [_, _, Some(h), Some(w)] if h == w => u32::try_from(h).ok(),
            _ => None,
        }
    }
}

/// `GraphProto`: inputs are field 11, outputs 12.
fn graph_tensors(r: &mut (impl Read + Seek), end: u64) -> Io<(Vec<Tensor>, Vec<Tensor>)> {
    let (mut inputs, mut outputs) = (Vec::new(), Vec::new());
    while let Some(f) = field(r, end)? {
        match f {
            Field::Bytes(11, len) => inputs.push(Tensor::parse(&bytes(r, len)?)),
            Field::Bytes(12, len) => outputs.push(Tensor::parse(&bytes(r, len)?)),
            Field::Bytes(_, len) => {
                r.seek(SeekFrom::Current(len as i64))?;
            }
            Field::Number(..) => {}
        }
    }
    Ok((inputs, outputs))
}

/// Tells detectors apart as zm-next does (`identify_model()` in its
/// `detect_model.cpp`), in the same order. zm-next also runs the model to learn
/// the sizes its file leaves open. Here those pass, except where only a size
/// could tell, and then the answer is `None` and zm-next works it out.
fn detector_format(inputs: &[Tensor], outputs: &[Tensor]) -> Option<&'static str> {
    let picture = inputs.iter().find(|t| t.is(FLOAT, 4))?;
    if picture.shape[1].is_some_and(|planes| planes != 3) {
        return None;
    }
    let sizes = inputs.iter().any(|t| t.is(INT64, 2));
    let labels = outputs.iter().any(|t| t.is(INT64, 2));
    let boxes = outputs.iter().any(|t| t.is(FLOAT, 3) && t.may_end_in(4));
    let scores = outputs.iter().any(|t| t.is(FLOAT, 2));
    if sizes && labels && boxes && scores {
        return Some("d_fine");
    }
    let named = |name: &str| outputs.iter().find(|t| t.name == name && t.is(FLOAT, 3));
    if named("dets").is_some_and(|t| t.may_end_in(4)) && named("labels").is_some() {
        return Some("rf_detr");
    }
    // One row for each cell of three grids.
    let cells = picture
        .square()
        .map(|side| [8, 16, 32].map(|step| u64::from(side / step).pow(2)))
        .map(|grids| grids.iter().sum::<u64>());
    if let (
        [Tensor {
            kind: FLOAT, shape, ..
        }],
        Some(cells),
    ) = (outputs, cells)
    {
        if matches!(shape[..], [_, Some(rows), Some(columns)] if rows == cells && columns >= 6) {
            return Some("yolox");
        }
    }
    let first = outputs.first()?;
    let rows_of_six = first.shape.last() == Some(&Some(6));
    (rows_of_six && (first.is(FLOAT, 2) || first.is(FLOAT, 3))).then_some("nms_free")
}

/// Sound models that name AudioSet's 527 sounds.
fn sound_model(inputs: &[Tensor], outputs: &[Tensor]) -> Option<Sound> {
    let input = inputs.first().filter(|t| t.kind == FLOAT)?;
    let names_sounds = |t: &Tensor| t.is(FLOAT, 2) && t.shape[1] == Some(527);
    outputs.first().filter(|t| names_sounds(t))?;
    Some(if input.shape.len() == 2 {
        Sound::Ced
    } else {
        Sound::Other
    })
}

/// The shapes of YOLO-seg's two outputs: rows of boxes, and mask prototypes.
fn finds_outlines(outputs: &[Tensor]) -> bool {
    let ranks: Vec<usize> = outputs.iter().map(|t| t.shape.len()).collect();
    matches!(ranks[..], [3, 4] | [4, 3])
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

/// The first number field `number` in a message held in memory.
fn number(msg: &[u8], number: u64) -> Option<u64> {
    let mut r = std::io::Cursor::new(msg);
    while let Ok(Some(f)) = field(&mut r, msg.len() as u64) {
        match f {
            Field::Number(n, value) if n == number => return Some(value),
            Field::Number(..) => {}
            Field::Bytes(_, len) => r.seek(SeekFrom::Current(len as i64)).map(|_| ()).ok()?,
        }
    }
    None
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

/// The bytes of model files, for tests that need one on disk.
#[cfg(test)]
pub(crate) mod fake {
    use super::{FLOAT, INT64, MAX_FIELD};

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

    /// A tensor's name, element type and shape. 0: a size left open.
    pub type Port<'a> = (&'a str, u64, &'a [u32]);

    fn value_info((name, kind, shape): &Port) -> Vec<u8> {
        let dims = shape.iter().map(|v| match v {
            0 => msg(1, &msg(2, b"height")),
            v => msg(1, &[vec![8], varint(u64::from(*v))].concat()),
        });
        let shape: Vec<u8> = dims.flatten().collect();
        let tensor = [vec![8], varint(*kind), msg(2, &shape)].concat();
        [msg(1, name.as_bytes()), msg(2, &msg(1, &tensor))].concat()
    }

    pub fn model(inputs: &[Port], outputs: &[Port], metadata: &[(&str, &str)]) -> Vec<u8> {
        // Weights come before the inputs, and are bigger than anything read.
        let mut graph = msg(5, &vec![0xff; (MAX_FIELD + 10) as usize]);
        graph.extend(msg(2, b"g"));
        for port in inputs {
            graph.extend(msg(11, &value_info(port)));
        }
        for port in outputs {
            graph.extend(msg(12, &value_info(port)));
        }
        let mut model = [vec![8, 9], msg(7, &graph)].concat();
        for (key, value) in metadata {
            let entry = [msg(1, key.as_bytes()), msg(2, value.as_bytes())].concat();
            model.extend(msg(14, &entry));
        }
        model
    }

    /// Something that takes a square picture.
    pub fn picture_model(side: Option<u32>, names: Option<&str>) -> Vec<u8> {
        with_outputs(side, names, &[])
    }

    /// The same with outputs of these ranks.
    pub fn with_outputs(side: Option<u32>, names: Option<&str>, ranks: &[usize]) -> Vec<u8> {
        let outputs: Vec<Port> = ranks
            .iter()
            .map(|rank| ("output", FLOAT, &[8; 4][..*rank]))
            .collect();
        let side = side.unwrap_or(0);
        let metadata = [("stride", "32"), ("names", names.unwrap_or_default())];
        let metadata = &metadata[..1 + usize::from(names.is_some())];
        model(
            &[("images", FLOAT, &[1, 3, side, side])],
            &outputs,
            metadata,
        )
    }

    pub fn yolo26(license: &str) -> Vec<u8> {
        let metadata = [("license", license), ("names", "{0: 'person', 1: 'car'}")];
        let metadata = &metadata[usize::from(license.is_empty())..];
        model(
            &[("images", FLOAT, &[0, 3, 0, 0])],
            &[("output0", FLOAT, &[0, 300, 6])],
            metadata,
        )
    }

    pub fn d_fine() -> Vec<u8> {
        model(
            &[
                ("images", FLOAT, &[0, 3, 640, 640]),
                ("orig_target_sizes", INT64, &[0, 2]),
            ],
            &[
                ("labels", INT64, &[0, 300]),
                ("boxes", FLOAT, &[0, 300, 4]),
                ("scores", FLOAT, &[0, 300]),
            ],
            &[],
        )
    }

    pub fn rf_detr(side: u32, variant: &str) -> Vec<u8> {
        let about = format!(r#"{{"schema_version":1,"variant":"{variant}"}}"#);
        model(
            &[("input", FLOAT, &[0, 3, side, side])],
            &[("dets", FLOAT, &[0, 0, 0]), ("labels", FLOAT, &[0, 0, 91])],
            &[("rfdetr_inference", &about)],
        )
    }

    pub fn yolox(side: u32) -> Vec<u8> {
        let cells = [8, 16, 32].map(|step| (side / step).pow(2)).iter().sum();
        model(
            &[("images", FLOAT, &[1, 3, side, side])],
            &[("output", FLOAT, &[1, cells, 85])],
            &[],
        )
    }

    pub fn ced() -> Vec<u8> {
        model(
            &[("waveform", FLOAT, &[0, 0])],
            &[("logits", FLOAT, &[0, 527])],
            &[],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a file called `name` with these bytes says.
    fn named(name: &str, bytes: &[u8]) -> ModelInfo {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        read(&path)
    }

    fn info(bytes: &[u8]) -> ModelInfo {
        named("model.onnx", bytes)
    }

    #[test]
    fn reads_the_input_size_and_the_class_names() {
        let model = fake::picture_model(
            Some(640),
            Some(r#"{0: 'person', 1: "driver's cab", 2: 'it\'s'}"#),
        );
        let got = info(&model);
        assert_eq!(got.input_size, Some(640));
        assert_eq!(got.class_names.unwrap(), ["person", "driver's cab", "it's"]);
        // A model that takes any size has a named dimension there.
        assert_eq!(info(&fake::picture_model(None, None)), ModelInfo::default());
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
            let got = info(&fake::with_outputs(Some(640), None, ranks));
            assert_eq!(got.outlines, outlines, "{ranks:?}");
            assert_eq!(got.input_size, Some(640));
        }
    }

    #[test]
    fn a_broken_file_says_nothing() {
        let model = fake::picture_model(Some(640), Some("{0: 'person'}"));
        for cut in [0, 1, 5, 40, model.len() - 3] {
            assert_eq!(info(&model[..cut]).class_names, None, "cut at {cut}");
        }
        let model = fake::d_fine();
        assert_eq!(info(&model[..model.len() - 3]).format, None);
        assert_eq!(info(b"#!/bin/sh\nexit 0\n"), ModelInfo::default());
        assert_eq!(info(&[0xff; 64]), ModelInfo::default());
        for names in ["", "{}", "{0: 'a', 2: 'b'}", "{0: 'a", "['a']", "{x: 'a'}"] {
            assert_eq!(parse_names(names), None, "{names}");
        }
    }

    #[test]
    fn a_model_brings_the_settings_of_its_family() {
        for (bytes, settings) in [
            (
                fake::d_fine(),
                json!({"input_size": 640, "conf_threshold": 0.5, "model_format": "d_fine"}),
            ),
            (
                fake::rf_detr(384, "rfdetr-nano"),
                json!({"input_size": 384, "conf_threshold": 0.4, "model_format": "rf_detr"}),
            ),
            (
                fake::yolox(640),
                json!({"input_size": 640, "conf_threshold": 0.25, "model_format": "yolox"}),
            ),
            (
                fake::yolox(416),
                json!({"input_size": 416, "conf_threshold": 0.5, "model_format": "yolox"}),
            ),
            // The server's own threshold was chosen for this one.
            (fake::yolo26(""), json!({"model_format": "nms_free"})),
            (fake::ced(), json!({"window_sec": 2, "hop_sec": 1})),
        ] {
            // Whatever it is called.
            assert_eq!(Value::Object(info(&bytes).settings()), settings);
        }
    }

    #[test]
    fn a_model_of_another_kind_brings_no_more_than_its_size() {
        let picture = ("images", FLOAT, &[1, 3, 640, 640][..]);
        let mel = ("mel", FLOAT, &[0, 1, 128, 0][..]);
        for (input, outputs) in [
            // YOLO without its end-to-end head, segmentation, and pose.
            (picture, vec![("output0", FLOAT, &[1, 84, 8400][..])]),
            (picture, vec![("output0", FLOAT, &[1, 300, 38][..])]),
            (picture, vec![("output0", FLOAT, &[1, 300, 57][..])]),
            // YOLOX, where the file leaves out how many rows there are.
            (picture, vec![("output", FLOAT, &[1, 0, 85][..])]),
            (
                ("x", FLOAT, &[1, 1, 640, 640][..]),
                vec![("o", FLOAT, &[1, 300, 6][..])],
            ),
            (mel, vec![("scores", FLOAT, &[0, 527][..])]),
        ] {
            let got = info(&fake::model(&[input], &outputs, &[]));
            assert_eq!(got.format, None, "{outputs:?}");
            let mut settings = got.settings();
            settings.remove("input_size");
            assert_eq!(settings, Map::new(), "{outputs:?}");
        }
        let efficient = fake::model(&[mel], &[("scores", FLOAT, &[0, 527])], &[]);
        assert_eq!(info(&efficient).sound, Some(Sound::Other));
    }

    #[test]
    fn a_licence_is_given_only_when_it_is_known() {
        let ultralytics = fake::yolo26("AGPL-3.0 License (https://ultralytics.com/license)");
        for (name, bytes, license) in [
            ("best.onnx", &ultralytics, Some("AGPL-3.0")),
            ("yolo26n.onnx", &fake::yolo26(""), Some("AGPL-3.0")),
            ("mine.onnx", &fake::yolo26(""), None),
            (
                "a.onnx",
                &fake::rf_detr(384, "rfdetr-nano"),
                Some("Apache-2.0"),
            ),
            ("a.onnx", &fake::rf_detr(880, "rfdetr-2xlarge"), None),
            ("d_fine_s.onnx", &fake::d_fine(), Some("Apache-2.0")),
            ("trained_here.onnx", &fake::d_fine(), None),
            ("yolox_s.onnx", &fake::yolox(640), Some("Apache-2.0")),
            // It isn't what its name says.
            ("yolox_s.onnx", &fake::d_fine(), None),
            ("ced-mini.onnx", &fake::ced(), Some("Apache-2.0")),
        ] {
            assert_eq!(named(name, bytes).license.as_deref(), license, "{name}");
        }
    }

    /// The real files, where there are any. Set `ZMNEXT_MODELS` to a folder with
    /// what zm-next's `fetch_detectors.sh` and `fetch_ced.py` made.
    #[test]
    fn the_real_models_are_told_apart() {
        let Ok(dir) = std::env::var("ZMNEXT_MODELS") else {
            return;
        };
        for (name, side, conf, format) in [
            ("d_fine_n", 640, 0.5, "d_fine"),
            ("d_fine_s", 640, 0.5, "d_fine"),
            ("rf_detr_nano", 384, 0.4, "rf_detr"),
            ("rf_detr_small", 512, 0.4, "rf_detr"),
            ("yolox_tiny", 416, 0.5, "yolox"),
            ("yolox_s", 640, 0.25, "yolox"),
        ] {
            let got = read(&Path::new(&dir).join(format!("{name}.onnx")));
            let want = json!({"input_size": side, "conf_threshold": conf, "model_format": format});
            assert_eq!(Value::Object(got.settings()), want, "{name}");
            assert_eq!(got.license.as_deref(), Some("Apache-2.0"), "{name}");
        }
        let yolo = read(&Path::new(&dir).join("yolo26n.onnx"));
        assert_eq!(yolo.format, Some("nms_free"));
        assert_eq!(yolo.license.as_deref(), Some("AGPL-3.0"));
        let ced = read(&Path::new(&dir).join("ced-mini.onnx"));
        assert_eq!(ced.sound, Some(Sound::Ced));
        assert_eq!(ced.license.as_deref(), Some("Apache-2.0"));
    }
}
