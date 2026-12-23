//! Comments out G130, the P2S startup prime line, without touching wipes, calibration or printing.
use crate::archive::{names, open, plate_gcode, read_entry, Archive};
use crate::error::{AppError, Result};
use crate::files::create_private;
use md5::{Digest, Md5};
use regex::bytes::Regex as BytesRegex;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const SETTINGS: &str = "Metadata/project_settings.config";
const LINE_LIMIT: usize = 1024 * 1024;
const MAX_COMMANDS: usize = 4096;

static FIRST_LAYER: LazyLock<BytesRegex> = LazyLock::new(|| {
    BytesRegex::new(
        r"(?i-u)^[ \t]*;[ \t]*(?:CHANGE_LAYER|LAYER_CHANGE|BEFORE_LAYER_CHANGE|LAYER[ \t]*:[ \t]*0)\b",
    )
    .unwrap()
});
static TEMPLATE: LazyLock<BytesRegex> =
    LazyLock::new(|| BytesRegex::new(r"(?i-u)^[ \t]*;[ \t]*machine_start_gcode[ \t]*=[ \t]*").unwrap());
static COMMAND: LazyLock<BytesRegex> = LazyLock::new(|| BytesRegex::new(r"(?i-u)^[ \t]*G130").unwrap());
// Inside the template a line break is written as a literal \n.
static TEMPLATE_COMMAND: LazyLock<BytesRegex> =
    LazyLock::new(|| BytesRegex::new(r"(?i-u)(?:^|\\n)[ \t]*G130").unwrap());
static SETTING_COMMAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^[ \t]*G130").unwrap());

/// G130 itself, not G1300 or G130.1.
fn whole_command(text: &[u8], end: usize) -> bool {
    text.get(end).is_none_or(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')))
}

struct Plan {
    /// Byte offsets where a semicolon is inserted.
    positions: Vec<u64>,
    size: u64,
}

fn failed() -> AppError {
    AppError::new("Không xử lý được Prime Line trong tệp in.", 500)
}

fn plan_plate(zip: &mut Archive, name: &str) -> Result<Plan> {
    let entry = zip.by_name(name).map_err(|_| failed())?;
    let size = entry.size();
    let mut reader = BufReader::new(entry);
    let (mut positions, mut offset, mut line) = (Vec::new(), 0u64, Vec::new());
    loop {
        line.clear();
        let limit = LINE_LIMIT as u64 + 1;
        let count = reader.by_ref().take(limit).read_until(b'\n', &mut line).map_err(|_| failed())?;
        if count == 0 || FIRST_LAYER.is_match(&line) {
            return Ok(Plan { positions, size });
        }
        if count > LINE_LIMIT {
            return Err(AppError::bad("Dòng G-code khởi động dài quá giới hạn để xử lý Prime Line."));
        }
        let mut add = |end: usize| positions.push(offset + end as u64 - 4);
        if let Some(found) = COMMAND.find(&line).filter(|m| whole_command(&line, m.end())) {
            add(found.end());
        }
        if let Some(key) = TEMPLATE.find(&line) {
            let template = &line[key.end()..];
            for found in TEMPLATE_COMMAND.find_iter(template) {
                if whole_command(template, found.end()) {
                    add(key.end() + found.end());
                }
            }
        }
        if positions.len() > MAX_COMMANDS {
            return Err(AppError::bad("Tệp có quá nhiều lệnh Prime Line trên một plate."));
        }
        offset += count as u64;
    }
}

fn plan_settings(zip: &mut Archive) -> Option<Vec<u8>> {
    let data = read_entry(zip, SETTINGS, LINE_LIMIT as u64)?;
    let mut settings: Value = serde_json::from_slice(&data).ok()?;
    let original = settings["machine_start_gcode"].as_str()?.to_string();
    let mut updated = String::with_capacity(original.len() + 8);
    let mut copied = 0;
    for found in SETTING_COMMAND.find_iter(&original) {
        if whole_command(original.as_bytes(), found.end()) {
            updated.push_str(&original[copied..found.end() - 4]);
            updated.push(';');
            copied = found.end() - 4;
        }
    }
    if copied == 0 && updated.is_empty() {
        return None;
    }
    updated.push_str(&original[copied..]);
    settings["machine_start_gcode"] = json!(updated);
    serde_json::to_vec(&settings).ok()
}

/// Copies the G-code with the planned semicolons and returns its new MD5.
fn rewrite(mut input: impl Read, output: &mut impl Write, positions: &[u64]) -> std::io::Result<String> {
    let mut hash = Md5::new();
    let mut offset = 0;
    let mut buffer = vec![0; 64 * 1024];
    let mut positions = positions.iter().peekable();
    loop {
        let next = positions.peek().map(|p| **p - offset);
        if next == Some(0) {
            hash.update(b";");
            output.write_all(b";")?;
            positions.next();
        }
        let next = positions.peek().map_or(u64::MAX, |p| **p - offset);
        let limit = buffer.len().min(usize::try_from(next).unwrap_or(usize::MAX));
        let count = input.read(&mut buffer[..limit])?;
        if count == 0 {
            return Ok(hex::encode_upper(hash.finalize()));
        }
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
        offset += count as u64;
    }
}

fn write_copy(
    zip: &mut Archive,
    output: &Path,
    plates: &BTreeMap<String, Plan>,
    settings: Option<&[u8]>,
) -> Option<()> {
    // Output is seekable, so sizes and CRC go in each local header as Bambu Studio writes them.
    let mut writer = ZipWriter::new(create_private(output).ok()?);
    let mut checksums = Vec::new();
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).ok()?;
        let name = entry.name().map(|name| name.into_owned()).unwrap_or_default();
        let mut options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        if let Some(time) = entry.last_modified() {
            options = options.last_modified_time(time);
        }
        if let Some(mode) = entry.unix_mode() {
            options = options.unix_permissions(mode);
        }
        if let Some(plan) = plates.get(&name) {
            drop(entry);
            writer.start_file(&name, options.large_file(plan.size > 0xf000_0000)).ok()?;
            let input = zip.by_index(index).ok()?;
            let checksum = rewrite(input, &mut writer, &plan.positions).ok()?;
            checksums.push((format!("{name}.md5"), checksum));
        } else if let Some(settings) = settings.filter(|_| name == SETTINGS) {
            writer.start_file(&name, options).ok()?;
            writer.write_all(settings).ok()?;
        } else if !name.strip_suffix(".md5").is_some_and(|plate| plates.contains_key(plate)) {
            writer.raw_copy_file(entry).ok()?;
        }
    }
    for (name, checksum) in checksums {
        writer.start_file(name, SimpleFileOptions::default()).ok()?;
        writer.write_all(checksum.as_bytes()).ok()?;
    }
    writer.finish().ok()?.sync_all().ok()
}

/// Rewrites the file in place. A file without a prime line is left byte-identical.
pub fn disable(path: &Path) -> Result<()> {
    let mut zip = open(path).ok_or_else(failed)?;
    let mut plates = BTreeMap::new();
    for name in names(&zip).into_iter().filter(|name| plate_gcode(name).is_some()) {
        let plan = plan_plate(&mut zip, &name)?;
        if !plan.positions.is_empty() {
            plates.insert(name, plan);
        }
    }
    let settings = plan_settings(&mut zip);
    if plates.is_empty() && settings.is_none() {
        return Ok(());
    }
    let mut output = path.as_os_str().to_owned();
    output.push(".prime-line");
    let output = PathBuf::from(output);
    let written = write_copy(&mut zip, &output, &plates, settings.as_deref())
        .and_then(|()| std::fs::rename(&output, path).ok());
    if written.is_none() {
        let _ = std::fs::remove_file(&output);
    }
    written.ok_or_else(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::tests::sample;

    #[test]
    fn comments_only_the_startup_prime_line() {
        let gcode = b"; machine_start_gcode = G28\\n G130 X1\\nG1300\\nG130\nG28\n  g130 X5\nG130.1\nG1300\n;LAYER_CHANGE\nG130 X9\n";
        let expected = "; machine_start_gcode = G28\\n ;G130 X1\\nG1300\\n;G130\nG28\n  ;g130 X5\nG130.1\nG1300\n;LAYER_CHANGE\nG130 X9\n";
        let settings = br#"{"b":1,"machine_start_gcode":"G28\n G130 X1\nG1300","a":2}"#;
        let model = vec![7u8; 5000];
        let file = sample(&[
            ("Metadata/plate_1.gcode", gcode),
            ("Metadata/plate_1.gcode.md5", b"OLD"),
            ("Metadata/plate_2.gcode", b"G28\n"),
            ("Metadata/plate_2.gcode.md5", b"KEEP"),
            (SETTINGS, settings),
            ("3D/3dmodel.model", &model),
        ]);
        disable(&file.0).unwrap();
        let mut zip = open(&file.0).unwrap();
        let mut read = |name: &str| read_entry(&mut zip, name, 1 << 20).unwrap();
        let written = read("Metadata/plate_1.gcode");
        assert_eq!(String::from_utf8_lossy(&written), expected);
        assert_eq!(read("Metadata/plate_1.gcode.md5"), hex::encode_upper(Md5::digest(&written)).into_bytes());
        assert_eq!(read("Metadata/plate_2.gcode.md5"), b"KEEP");
        assert_eq!(read(SETTINGS), br#"{"b":1,"machine_start_gcode":"G28\n ;G130 X1\nG1300","a":2}"#);
        assert_eq!(read("3D/3dmodel.model"), model);
        // Bit 3 of the flags marks a data descriptor, which the printer's reader may not accept.
        let raw = std::fs::read(&file.0).unwrap();
        assert_eq!(raw[6] & 8, 0);
    }

    #[test]
    fn leaves_files_without_a_prime_line_untouched() {
        let file = sample(&[("Metadata/plate_1.gcode", b"G28\n;LAYER:0\nG130\n")]);
        let before = std::fs::read(&file.0).unwrap();
        disable(&file.0).unwrap();
        assert_eq!(std::fs::read(&file.0).unwrap(), before);
    }
}
