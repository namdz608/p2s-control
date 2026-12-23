//! Reads plates, filaments and thumbnails from a sliced .gcode.3mf. Blocking; run off the async threads.
use crate::error::{AppError, Result};
use crate::printer_state::js_number;
use crate::xml;
use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use zip::ZipArchive;

pub type Archive = ZipArchive<BufReader<File>>;

const METADATA_LIMIT: u64 = 1024 * 1024;
const PREVIEW_LIMIT: u64 = 2 * 1024 * 1024;

pub fn open(path: &Path) -> Option<Archive> {
    ZipArchive::new(BufReader::new(File::open(path).ok()?)).ok()
}

/// Entry names that decode as text; anything else cannot be a file this app needs.
pub fn names(zip: &Archive) -> Vec<String> {
    zip.file_names().filter_map(|name| Some(name.ok()?.into_owned())).collect()
}

/// Reads one entry, or None when it is missing, damaged or larger than `limit`.
pub fn read_entry(zip: &mut Archive, name: &str, limit: u64) -> Option<Vec<u8>> {
    let entry = zip.by_name(name).ok()?;
    let mut data = Vec::new();
    entry.take(limit + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 <= limit).then_some(data)
}

/// `Metadata/<prefix><1-999><suffix>`, case-insensitive like the slicers' own readers.
fn numbered(name: &str, prefix: &str, suffix: &str) -> Option<u32> {
    let name = name.to_ascii_lowercase();
    let digits = name.strip_prefix("metadata/")?.strip_prefix(prefix)?.strip_suffix(suffix)?;
    let valid = (1..=3).contains(&digits.len())
        && !digits.starts_with('0')
        && digits.bytes().all(|b| b.is_ascii_digit());
    digits.parse().ok().filter(|_| valid)
}

pub fn plate_gcode(name: &str) -> Option<u32> {
    let exact = name.starts_with("Metadata/plate_") && name.ends_with(".gcode");
    numbered(name, "plate_", ".gcode").filter(|_| exact)
}

fn preview_rank(name: &str) -> Option<(u8, u32)> {
    let kinds = [("plate_", ".png"), ("top_", ".png"), ("plate_", "_small.png"), ("pick_", ".png")];
    let mut kinds = kinds.iter().enumerate();
    kinds
        .find_map(|(rank, (prefix, suffix))| Some((rank as u8, numbered(name, prefix, suffix)?)))
        .or_else(|| name.eq_ignore_ascii_case("Metadata/thumbnail.png").then_some((4, 0)))
}

/// The best thumbnail for a plate, or for the first plate when none is given.
pub fn read_plate_preview(path: &Path, plate: Option<u32>) -> Option<(Vec<u8>, &'static str)> {
    let mut zip = open(path)?;
    let mut candidates: Vec<_> = names(&zip)
        .into_iter()
        .filter_map(|name| Some((preview_rank(&name)?, name)))
        .filter(|((rank, number), _)| plate.is_none_or(|plate| *rank < 4 && *number == plate))
        .collect();
    candidates.sort();
    candidates.into_iter().find_map(|(_, name)| {
        let body = read_entry(&mut zip, &name, PREVIEW_LIMIT)?;
        let kind = match body.as_slice() {
            [0x89, b'P', b'N', b'G', ..] if body.len() > 8 => "image/png",
            [0xff, 0xd8, 0xff, _, ..] => "image/jpeg",
            _ => return None,
        };
        Some((body, kind))
    })
}

fn color(value: Option<&str>) -> &str {
    let hex = |c: &&str| c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit());
    value.filter(hex).unwrap_or("#9a9fa4")
}

fn positive(value: Option<&str>) -> Value {
    let number = value.and_then(|v| v.parse::<f64>().ok()).filter(|n| n.is_finite() && *n != 0.0);
    js_number(number)
}

fn plate_details(plate: &xml::Node, numbers: &[u32]) -> Result<Option<Value>> {
    let invalid = || AppError::bad("Bảng vật liệu trong tệp không hợp lệ.");
    let number = plate.metadata("index").and_then(|index| index.parse::<u32>().ok());
    let Some(number) = number.filter(|n| numbers.contains(n)) else {
        return Ok(None);
    };
    let mut filaments = Vec::new();
    let mut highest = 0;
    for filament in plate.children("filament") {
        let id = filament.attribute("id").and_then(|id| id.parse::<u32>().ok()).ok_or_else(invalid)?;
        highest = highest.max(id);
        filaments.push((
            id,
            json!({
                "id": id,
                "type": filament.attribute("type").unwrap_or("").chars().take(40).collect::<String>(),
                "color": color(filament.attribute("color")),
                "grams": positive(filament.attribute("used_g")),
            }),
        ));
    }
    let maps = plate.metadata("filament_maps").filter(|maps| !maps.is_empty());
    let count = maps.map_or(highest, |maps| maps.split_whitespace().count() as u32);
    if !(1..=64).contains(&count) || filaments.iter().any(|(id, _)| !(1..=count).contains(id)) {
        return Err(invalid());
    }
    Ok(Some(json!({
        "number": number,
        "filamentCount": count,
        "filaments": filaments.into_iter().map(|(_, filament)| filament).collect::<Vec<_>>(),
        "seconds": positive(plate.metadata("prediction")),
    })))
}

/// Returns the sorted `plates` of a sliced project.
pub fn inspect(path: &Path) -> Result<Value> {
    let mut zip = open(path).ok_or_else(|| AppError::bad("Tệp không phải kho lưu trữ 3MF hợp lệ."))?;
    let mut total = 0u64;
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).map_err(|_| AppError::bad("Không đọc được tệp 3MF."))?;
        total = total.saturating_add(entry.size());
        if index >= 10_000 || total > 2 << 30 {
            return Err(AppError::bad("Tệp 3MF có quá nhiều dữ liệu."));
        }
    }
    let numbers: Vec<u32> = names(&zip).iter().filter_map(|name| plate_gcode(name)).collect();
    let not_sliced = || {
        AppError::bad(
            "Chọn .gcode.3mf đã slice trong Bambu Studio/OrcaSlicer, không phải mô hình 3MF chưa slice.",
        )
    };
    let name = "Metadata/slice_info.config";
    let size = zip.by_name(name).map_err(|_| not_sliced())?.size();
    if size > METADATA_LIMIT {
        return Err(AppError::bad("Metadata của tệp vượt quá 1 MB."));
    }
    let metadata =
        read_entry(&mut zip, name, METADATA_LIMIT).ok_or_else(|| AppError::bad("Metadata không hợp lệ."))?;
    let metadata = String::from_utf8_lossy(&metadata);
    let entity = metadata.to_ascii_uppercase().contains("<!ENTITY");
    let root = xml::parse(metadata.trim_start_matches('\u{feff}'));
    let root = root.filter(|_| !entity && !numbers.is_empty()).ok_or_else(not_sliced)?;
    let mut plates = Vec::new();
    if root.name == "config" {
        for plate in root.children("plate") {
            plates.extend(plate_details(plate, &numbers)?);
        }
    }
    if plates.is_empty() {
        return Err(AppError::bad("Không tìm thấy plate in hợp lệ trong tệp."));
    }
    plates.sort_by_key(|plate| plate["number"].as_u64());
    Ok(Value::Array(plates))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use zip::write::SimpleFileOptions;

    /// A temporary .3mf that is deleted after the test.
    pub struct Sample(pub PathBuf);
    impl Drop for Sample {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub fn sample(entries: &[(&str, &[u8])]) -> Sample {
        let name = format!("p2s-{}.3mf", hex::encode(crate::files::random::<6>().unwrap()));
        let path = std::env::temp_dir().join(name);
        let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
        for (name, data) in entries {
            writer.start_file(*name, SimpleFileOptions::default()).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
        Sample(path)
    }

    pub const SLICE_INFO: &[u8] = br##"<?xml version="1.0"?><config><plate>
        <metadata key="index" value="2"/><metadata key="prediction" value="3600"/>
        <metadata key="filament_maps" value="1 1 1"/>
        <filament id="1" type="PLA" color="#FA6644" used_g="12.5"/><filament id="3" type="PETG" color="bad"/>
        </plate><plate><metadata key="index" value="9"/></plate></config>"##;

    #[test]
    fn reads_only_plates_that_have_gcode() {
        let file = sample(&[("Metadata/slice_info.config", SLICE_INFO), ("Metadata/plate_2.gcode", b"G28")]);
        let expected = json!([{ "number": 2, "filamentCount": 3, "seconds": 3600, "filaments": [
            { "id": 1, "type": "PLA", "color": "#FA6644", "grams": 12.5 },
            { "id": 3, "type": "PETG", "color": "#9a9fa4", "grams": null },
        ]}]);
        assert_eq!(inspect(&file.0).unwrap(), expected);
    }

    #[test]
    fn refuses_unsliced_unsafe_and_inconsistent_files() {
        let gcode: (&str, &[u8]) = ("Metadata/plate_2.gcode", b"G28");
        let info = |text: &'static [u8]| ("Metadata/slice_info.config", text);
        let bad_id = b"<config><plate><metadata key='index' value='2'/><metadata key='filament_maps' value='1'/><filament id='2'/></plate></config>";
        for entries in [
            vec![info(SLICE_INFO)],
            vec![gcode],
            vec![gcode, info(b"<!DOCTYPE x><config/>")],
            vec![gcode, info(b"<config><plate></config>")],
            vec![gcode, info(b"<config/>")],
            vec![gcode, info(bad_id)],
        ] {
            let file = sample(&entries);
            assert_eq!(inspect(&file.0).unwrap_err().status, 400);
        }
        let text = sample(&[]);
        std::fs::write(&text.0, "not a zip").unwrap();
        assert!(inspect(&text.0).is_err());
    }

    #[test]
    fn preview_prefers_the_full_image_of_the_requested_plate() {
        let png = |tag: u8| [&b"\x89PNG\r\n\x1a\n"[..], &[tag; 4]].concat();
        let (small, large, other, thumb) = (png(1), png(2), png(3), png(4));
        let file = sample(&[
            ("Metadata/plate_1_small.png", &small),
            ("Metadata/plate_1.png", &large),
            ("Metadata/plate_2.png", &other),
            ("Metadata/plate_3.png", b"not an image"),
            ("Metadata/thumbnail.png", &thumb),
        ]);
        let read = |plate| read_plate_preview(&file.0, plate).map(|(body, _)| body);
        assert_eq!(read(Some(1)), Some(large.clone()));
        assert_eq!(read(Some(2)), Some(other));
        assert_eq!(read(Some(3)), None);
        assert_eq!(read(None), Some(large));
    }
}
