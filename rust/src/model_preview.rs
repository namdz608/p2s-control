//! Extracts the meshes of one plate for the browser's 3D viewer. Blocking; run off the async threads.
use crate::archive::{names, open, read_entry, Archive};
use crate::error::{AppError, Result};
use crate::xml::{self, local_name, Node};
use flate2::{write::GzEncoder, Compression};
use meshopt::{simplify, simplify_sloppy, typed_to_bytes, SimplifyOptions, VertexDataAdapter};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

const ROOT: &str = "3D/3dmodel.model";
const SETTINGS: &str = "Metadata/model_settings.config";
const MODEL_LIMIT: u64 = 512 << 20;
const PART_LIMIT: u64 = 256 << 20;
const SOURCE_VALUES: usize = 9_000_000;
const PREVIEW_INDICES: usize = 65_000 * 3;
const PLATE_FACE_LIMIT: usize = 750_000;
type Matrix = [f64; 12];
const IDENTITY: Matrix = [1., 0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0.];

fn invalid() -> AppError {
    AppError::new("Không đọc được mô hình 3D trong tệp in.", 422)
}
fn oversized() -> AppError {
    AppError::new("Mô hình quá lớn để xem 3D trong trình duyệt.", 422)
}
fn unavailable() -> AppError {
    AppError::new("Tệp không có mô hình 3D cho plate này.", 404)
}

struct Reference {
    object: String,
    transform: Option<String>,
    path: Option<String>,
    hidden: bool,
}

struct Mesh {
    positions: Vec<f32>,
    indices: Vec<u32>,
}

#[derive(Default)]
struct Object {
    components: Vec<Reference>,
    /// Meshes split by painted filament; 0 means unpainted.
    meshes: Option<Vec<(u32, Mesh)>>,
}

#[derive(Default)]
struct Document {
    build: Vec<Reference>,
    objects: HashMap<String, Object>,
}

/// Drops unused vertices and renumbers the rest in order of use.
fn compact(positions: &[f32], mut indices: Vec<u32>) -> Mesh {
    let mut remap = vec![u32::MAX; positions.len() / 3];
    let mut used = Vec::new();
    for index in &mut indices {
        let vertex = *index as usize;
        if remap[vertex] == u32::MAX {
            remap[vertex] = (used.len() / 3) as u32;
            used.extend_from_slice(&positions[vertex * 3..vertex * 3 + 3]);
        }
        *index = remap[vertex];
    }
    Mesh { positions: used, indices }
}

fn sloppy(mesh: &Mesh, target: usize) -> Result<Vec<u32>> {
    let adapter = VertexDataAdapter::new(typed_to_bytes(&mesh.positions), 12, 0).map_err(|_| invalid())?;
    Ok(simplify_sloppy(&mesh.indices, &adapter, target, 1.0, None))
}

fn preview_mesh(positions: &[f32], indices: Vec<u32>) -> Result<Mesh> {
    let vertices = positions.len() / 3;
    if indices.is_empty() || indices.iter().any(|index| *index as usize >= vertices) {
        return Err(invalid());
    }
    let mut mesh = compact(positions, indices);
    if mesh.indices.len() <= PREVIEW_INDICES {
        return Ok(mesh);
    }
    // Limit the input of the topology-aware pass, which needs memory per vertex and triangle.
    if mesh.indices.len() > PREVIEW_INDICES * 4 {
        let coarse = sloppy(&mesh, PREVIEW_INDICES * 3)?;
        if coarse.is_empty() || coarse.len() > PREVIEW_INDICES * 4 {
            return Err(oversized());
        }
        mesh = compact(&mesh.positions, coarse);
    }
    let reduced = reduce_indices(&mesh, PREVIEW_INDICES)?;
    if reduced.is_empty() || reduced.len() > PREVIEW_INDICES {
        return Err(oversized());
    }
    Ok(compact(&mesh.positions, reduced))
}

fn reduce_indices(mesh: &Mesh, target: usize) -> Result<Vec<u32>> {
    let adapter = VertexDataAdapter::new(typed_to_bytes(&mesh.positions), 12, 0).map_err(|_| invalid())?;
    let reduced = simplify(&mesh.indices, &adapter, target, 0.01, SimplifyOptions::None, None);
    if reduced.is_empty() || reduced.len() > target {
        return sloppy(mesh, target);
    }
    Ok(reduced)
}

/// The filament covering most of a painted triangle, from the slicer's subdivision code.
fn painted_filament(code: &str) -> u32 {
    if code.is_empty() || code.len() > 1024 {
        return 0;
    }
    let mut digits = code.chars().rev().map(|c| c.to_digit(16));
    let mut leaves = vec![1.0f64];
    let mut weights: Vec<(u32, f64)> = Vec::new();
    while let Some(weight) = leaves.pop() {
        let Some(Some(value)) = digits.next() else {
            return 0;
        };
        let splits = value & 3;
        if splits > 0 {
            leaves.extend((0..=splits).map(|_| weight / f64::from(splits + 1)));
            continue;
        }
        let mut filament = value >> 2;
        if filament == 3 {
            loop {
                let Some(Some(extra)) = digits.next() else {
                    return 0;
                };
                filament += extra;
                if extra != 15 || filament > 64 {
                    break;
                }
            }
        }
        if filament > 64 {
            return 0;
        }
        match weights.iter_mut().find(|(known, _)| *known == filament) {
            Some((_, total)) => *total += weight,
            None => weights.push((filament, weight)),
        }
    }
    if digits.next().is_some() {
        return 0;
    }
    let mut best = (0, 0.0);
    for (filament, weight) in weights {
        if weight > best.1 {
            best = (filament, weight);
        }
    }
    best.0
}

fn attributes<const N: usize>(tag: &BytesStart<'_>, wanted: [&str; N]) -> Result<[Option<String>; N]> {
    let mut found = [const { None }; N];
    for attribute in tag.attributes().with_checks(false) {
        let attribute = attribute.map_err(|_| invalid())?;
        if let Some(index) = wanted.iter().position(|name| *name == local_name(attribute.key.as_ref())) {
            found[index] = Some(attribute.value.to_string());
        }
    }
    Ok(found)
}

fn reference(tag: &BytesStart<'_>) -> Result<Reference> {
    let [object, transform, path, printable] =
        attributes(tag, ["objectid", "transform", "path", "printable"])?;
    let hidden = matches!(printable.as_deref(), Some("0" | "false"));
    Ok(Reference { object: object.unwrap_or_default(), transform, path, hidden })
}

/// Vertices and triangles of the mesh being read, with triangles grouped by painted filament.
#[derive(Default)]
struct Source {
    positions: Vec<f32>,
    groups: Vec<(u32, Vec<u32>)>,
    triangles: usize,
}

impl Source {
    fn vertex(&mut self, tag: &BytesStart<'_>) -> Result<()> {
        if self.positions.len() + 3 > SOURCE_VALUES {
            return Err(oversized());
        }
        for value in attributes(tag, ["x", "y", "z"])? {
            let value = value.and_then(|v| v.trim().parse::<f32>().ok());
            self.positions.push(value.filter(|v| v.is_finite()).ok_or_else(invalid)?);
        }
        Ok(())
    }

    fn triangle(&mut self, tag: &BytesStart<'_>) -> Result<()> {
        self.triangles += 1;
        if self.triangles > SOURCE_VALUES / 3 {
            return Err(oversized());
        }
        let [a, b, c, paint] = attributes(tag, ["v1", "v2", "v3", "paint_color"])?;
        let filament = painted_filament(paint.as_deref().unwrap_or(""));
        let index = self.groups.iter().position(|(known, _)| *known == filament);
        let index = index.unwrap_or_else(|| {
            self.groups.push((filament, Vec::new()));
            self.groups.len() - 1
        });
        for vertex in [a, b, c] {
            let vertex = vertex.and_then(|v| v.trim().parse::<u32>().ok());
            self.groups[index].1.push(vertex.ok_or_else(invalid)?);
        }
        Ok(())
    }
}

/// Streams the XML: some parts are too large to hold as a tree.
fn parse_model(input: impl BufRead) -> Result<Document> {
    let mut reader = Reader::from_reader(input);
    let mut buffer = Vec::new();
    let mut document = Document::default();
    let mut tags: Vec<String> = Vec::new();
    let mut object: Option<(String, Object)> = None;
    let mut source: Option<Source> = None;
    let (mut stored, mut is_model) = (0, false);
    loop {
        buffer.clear();
        let event = reader.read_event_into(&mut buffer).map_err(|_| invalid())?;
        let (tag, closes) = match &event {
            Event::Start(tag) => (Some(tag), false),
            Event::Empty(tag) => (Some(tag), true),
            Event::End(_) => (None, true),
            Event::DocType(_) => return Err(invalid()),
            Event::Eof if is_model && tags.is_empty() => return Ok(document),
            Event::Eof => return Err(invalid()),
            _ => continue,
        };
        if let Some(tag) = tag {
            let qualified = tag.name();
            let name = local_name(qualified.as_ref());
            match (tags.last().map_or("", String::as_str), name) {
                ("vertices", "vertex") => {
                    if let Some(source) = &mut source {
                        source.vertex(tag)?;
                    }
                }
                ("triangles", "triangle") => {
                    if let Some(source) = &mut source {
                        source.triangle(tag)?;
                    }
                }
                ("", "model") => is_model = true,
                ("resources", "object") => {
                    if document.objects.len() >= 20_000 {
                        return Err(oversized());
                    }
                    let [id] = attributes(tag, ["id"])?;
                    object = Some((id.unwrap_or_default(), Object::default()));
                }
                ("components", "component") => {
                    if let Some((_, object)) = &mut object {
                        if object.components.len() >= 20_000 {
                            return Err(oversized());
                        }
                        object.components.push(reference(tag)?);
                    }
                }
                ("build", "item") => {
                    if document.build.len() >= 20_000 {
                        return Err(oversized());
                    }
                    document.build.push(reference(tag)?);
                }
                ("object", "mesh") if object.is_some() => source = Some(Source::default()),
                _ => {}
            }
            tags.push(name.to_string());
            if tags.len() > 32 {
                return Err(invalid());
            }
        }
        if !closes {
            continue;
        }
        let closed = tags.pop().ok_or_else(invalid)?;
        match (tags.last().map_or("", String::as_str), closed.as_str()) {
            ("object", "mesh") => {
                if let (Some(source), Some((_, object))) = (source.take(), &mut object) {
                    if source.triangles == 0 {
                        return Err(invalid());
                    }
                    let mut meshes = Vec::new();
                    for (filament, indices) in source.groups {
                        let mesh = preview_mesh(&source.positions, indices)?;
                        stored += mesh.positions.len() + mesh.indices.len();
                        if stored > SOURCE_VALUES {
                            return Err(oversized());
                        }
                        meshes.push((filament, mesh));
                    }
                    object.meshes = Some(meshes);
                }
            }
            ("resources", "object") => document.objects.extend(object.take()),
            _ => {}
        }
    }
}

/// Resolves a part path against the model that refers to it, without leaving the archive root.
fn model_path(name: &str, reference: Option<&str>) -> String {
    let Some(reference) = reference.filter(|r| !r.is_empty()) else {
        return name.into();
    };
    let folder = name.rsplit_once('/').map_or("", |(folder, _)| folder);
    let base = if reference.starts_with('/') { "" } else { folder };
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(reference.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn matrix(value: Option<&str>) -> Result<Matrix> {
    let Some(value) = value else {
        return Ok(IDENTITY);
    };
    let values: Option<Vec<f64>> =
        value.split_whitespace().map(|v| v.parse().ok().filter(|v: &f64| v.is_finite())).collect();
    values.and_then(|v| v.try_into().ok()).ok_or_else(invalid)
}

/// 3MF stores the three basis vectors followed by translation.
fn multiply(parent: &Matrix, child: &Matrix) -> Matrix {
    std::array::from_fn(|index| {
        let row = index % 3;
        let column = index - row;
        let moved = if column == 9 { parent[index] } else { 0.0 };
        (0..3).map(|k| parent[row + 3 * k] * child[column + k]).sum::<f64>() + moved
    })
}

struct Scene {
    zip: Archive,
    total: u64,
    documents: HashMap<String, Document>,
    settings: Option<Node>,
    colors: Vec<(String, String)>,
    mesh_ids: HashMap<(String, String), usize>,
    /// Which document, object and mesh each output mesh comes from.
    meshes: Vec<(String, String, usize)>,
    instances: Vec<Value>,
    ancestors: Vec<(String, String)>,
    faces: usize,
    visited: usize,
}

impl Scene {
    fn load(&mut self, name: &str) -> Result<()> {
        if self.documents.contains_key(name) {
            return Ok(());
        }
        let allowed = name.starts_with("3D/") && name.to_ascii_lowercase().ends_with(".model");
        let entry = self.zip.by_name(name).ok().filter(|_| allowed).ok_or_else(invalid)?;
        self.total += entry.size();
        if self.total > MODEL_LIMIT || entry.size() > PART_LIMIT {
            return Err(oversized());
        }
        let document = parse_model(BufReader::with_capacity(1 << 16, entry.take(PART_LIMIT)))?;
        self.documents.insert(name.into(), document);
        Ok(())
    }

    fn color(&self, extruder: Option<&str>) -> Option<&str> {
        self.colors.iter().find(|(id, _)| Some(id.as_str()) == extruder).map(|(_, color)| color.as_str())
    }

    fn add(&mut self, name: &str, id: &str, transform: &Matrix, owner: &str) -> Result<()> {
        let assigned = self.settings.as_ref().and_then(|config| {
            config.children("object").find(|object| object.attribute("id") == Some(owner))
        });
        let part =
            assigned.and_then(|object| object.children("part").find(|part| part.attribute("id") == Some(id)));
        if let Some("support_enforcer" | "support_blocker" | "negative_part" | "modifier" | "modifier_part") =
            part.and_then(|part| part.attribute("subtype"))
        {
            return Ok(());
        }
        let color = self
            .color(part.and_then(|part| part.metadata("extruder")))
            .or_else(|| self.color(assigned.and_then(|object| object.metadata("extruder"))))
            .map(str::to_string);
        self.visited += 1;
        if self.visited > 20_000 {
            return Err(oversized());
        }
        let key = (name.to_string(), id.to_string());
        let too_deep = self.ancestors.contains(&key) || self.ancestors.len() >= 32;
        if too_deep || !transform.iter().all(|value| value.is_finite()) {
            return Err(invalid());
        }
        self.load(name)?;
        let object = self.documents[name].objects.get(id).ok_or_else(invalid)?;
        let Some(meshes) = &object.meshes else {
            let mut children = Vec::new();
            for component in &object.components {
                let target = model_path(name, component.path.as_deref());
                let child = multiply(transform, &matrix(component.transform.as_deref())?);
                children.push((target, component.object.clone(), child));
            }
            self.ancestors.push(key);
            for (target, child, transform) in children {
                self.add(&target, &child, &transform, owner)?;
            }
            self.ancestors.pop();
            return Ok(());
        };
        let start = *self.mesh_ids.entry(key).or_insert_with(|| {
            let start = self.meshes.len();
            self.meshes.extend((0..meshes.len()).map(|index| (name.into(), id.into(), index)));
            start
        });
        let only = (self.colors.len() == 1).then(|| self.colors[0].1.as_str());
        let mut instances = Vec::new();
        for (index, (filament, mesh)) in meshes.iter().enumerate() {
            if self.instances.len() + instances.len() >= 2000 {
                return Err(oversized());
            }
            self.faces += mesh.indices.len() / 3;
            let mut instance = json!({ "mesh": start + index, "matrix": transform });
            let painted = self.color(Some(&filament.to_string()));
            if let Some(color) = painted.or(color.as_deref()).or(only) {
                instance["color"] = json!(color);
            }
            instances.push(instance);
        }
        self.instances.append(&mut instances);
        Ok(())
    }

    fn fit_face_budget(&mut self) -> Result<()> {
        if self.faces <= PLATE_FACE_LIMIT {
            return Ok(());
        }
        // Reserve a face for each instance, then scale the rest of each shared mesh
        // by the same ratio. Counts include every use of the mesh on the plate.
        let extra_budget = (PLATE_FACE_LIMIT - self.instances.len()) as u64;
        let extra_faces = (self.faces - self.instances.len()) as u64;
        for (name, id, part) in &self.meshes {
            let (_, mesh) = self
                .documents
                .get_mut(name)
                .and_then(|document| document.objects.get_mut(id))
                .and_then(|object| object.meshes.as_mut())
                .and_then(|meshes| meshes.get_mut(*part))
                .ok_or_else(invalid)?;
            let faces = mesh.indices.len() / 3;
            let target = 1 + ((faces as u64 - 1) * extra_budget / extra_faces) as usize;
            if target == faces {
                continue;
            }
            let mut indices = reduce_indices(mesh, target * 3)?;
            if indices.is_empty() || indices.len() > target * 3 {
                // Keep a representative set of source faces when the simplifier
                // cannot meet a tight target for this geometry.
                indices = (0..target)
                    .flat_map(|face| {
                        let start = (face as u64 * faces as u64 / target as u64) as usize * 3;
                        mesh.indices[start..start + 3].iter().copied()
                    })
                    .collect();
            }
            *mesh = compact(&mesh.positions, indices);
        }
        Ok(())
    }

    fn write(&self) -> std::io::Result<Vec<u8>> {
        let mut output = GzEncoder::new(Vec::new(), Compression::fast());
        output.write_all(b"{\"meshes\":[")?;
        for (index, (name, id, part)) in self.meshes.iter().enumerate() {
            let object = &self.documents[name].objects[id];
            let mesh = &object.meshes.as_ref().expect("only objects with meshes are listed")[*part].1;
            output.write_all(if index > 0 { b",{\"positions\":" } else { b"{\"positions\":" })?;
            serde_json::to_writer(&mut output, &mesh.positions)?;
            output.write_all(b",\"indices\":")?;
            serde_json::to_writer(&mut output, &mesh.indices)?;
            output.write_all(b"}")?;
        }
        output.write_all(b"],\"instances\":")?;
        serde_json::to_writer(&mut output, &self.instances)?;
        output.write_all(b"}")?;
        output.finish()
    }
}

/// Which build items belong to the plate, matched by object and copy number.
fn select_items(build: &[Reference], settings: Option<&Node>, plate: u32, only_plate: bool) -> Vec<bool> {
    let plates: Vec<&Node> = settings.into_iter().flat_map(|config| config.children("plate")).collect();
    let selected =
        plates.iter().find(|p| p.metadata("plater_id").and_then(|id| id.parse::<u32>().ok()) == Some(plate));
    let members: Vec<(Option<&str>, Option<&str>)> = selected
        .into_iter()
        .flat_map(|plate| plate.children("model_instance"))
        .map(|item| (item.metadata("object_id"), item.metadata("instance_id")))
        .collect();
    if members.is_empty() && only_plate && plates.len() <= 1 {
        return vec![true; build.len()];
    }
    let mut copies: HashMap<&str, u32> = HashMap::new();
    let mut included = Vec::new();
    for item in build {
        let count = copies.entry(&item.object).or_default();
        let instance = count.to_string();
        *count += 1;
        included.push(members.contains(&(Some(item.object.as_str()), Some(instance.as_str()))));
    }
    included
}

/// Returns gzip-compressed JSON with `meshes` and `instances`.
pub fn read_plate_model(path: &Path, plate: u32, only_plate: bool, filaments: &Value) -> Result<Vec<u8>> {
    let mut zip = open(path).ok_or_else(invalid)?;
    let names = names(&zip);
    if !names.iter().any(|name| name == ROOT) {
        return Err(unavailable());
    }
    let mut settings = None;
    if names.iter().any(|name| name == SETTINGS) {
        let data = read_entry(&mut zip, SETTINGS, 1 << 20).ok_or_else(oversized)?;
        let text = String::from_utf8_lossy(&data);
        settings = Some(xml::parse(text.trim_start_matches('\u{feff}')).ok_or_else(invalid)?);
    }
    let colors = filaments.as_array().into_iter().flatten().filter_map(|filament| {
        let color = filament["color"].as_str().filter(|c| c.len() == 7 && c.starts_with('#'))?;
        Some((filament["id"].to_string(), color.to_string()))
    });
    let mut scene = Scene {
        zip,
        total: 0,
        documents: HashMap::new(),
        settings,
        colors: colors.collect(),
        mesh_ids: HashMap::new(),
        meshes: Vec::new(),
        instances: Vec::new(),
        ancestors: Vec::new(),
        faces: 0,
        visited: 0,
    };
    scene.load(ROOT)?;
    let build = std::mem::take(&mut scene.documents.get_mut(ROOT).ok_or_else(invalid)?.build);
    let included = select_items(&build, scene.settings.as_ref(), plate, only_plate);
    for (item, included) in build.iter().zip(included) {
        if included && !item.hidden {
            let name = model_path(ROOT, item.path.as_deref());
            scene.add(&name, &item.object, &matrix(item.transform.as_deref())?, &item.object)?;
        }
    }
    if scene.instances.is_empty() {
        return Err(unavailable());
    }
    scene.fit_face_budget()?;
    scene.write().map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::tests::sample;

    fn read(entries: &[(&str, &[u8])], plate: u32, only: bool, filaments: Value) -> Result<Value> {
        let file = sample(entries);
        let data = read_plate_model(&file.0, plate, only, &filaments)?;
        Ok(serde_json::from_reader(flate2::read::GzDecoder::new(&data[..])).unwrap())
    }

    const TRIANGLE: &str = "<mesh><vertices><vertex x='0' y='0' z='0'/><vertex x='1' y='0' z='0'/>\
        <vertex x='0' y='1' z='0.5'/><vertex x='9' y='9' z='9'/></vertices><triangles>\
        <triangle v1='0' v2='1' v3='2'/><triangle v1='0' v2='1' v3='2' paint_color='8'/></triangles></mesh>";

    #[test]
    fn follows_components_transforms_and_plate_membership() {
        let part = format!("<model><resources><object id='5'>{TRIANGLE}</object></resources></model>");
        let root = "<m:model xmlns:m='x' xmlns:p='y'><m:resources><m:object id='1'><m:components>\
            <m:component objectid='5' p:path='/3D/Objects/a.model' transform='1 0 0 0 1 0 0 0 1 10 0 0'/>\
            </m:components></m:object></m:resources><m:build>\
            <m:item objectid='1' transform='2 0 0 0 2 0 0 0 2 1 2 3'/><m:item objectid='1'/></m:build></m:model>";
        let settings = "<config><object id='1'><metadata key='extruder' value='1'/></object>\
            <plate><metadata key='plater_id' value='1'/><model_instance><metadata key='object_id' value='1'/>\
            <metadata key='instance_id' value='0'/></model_instance></plate>\
            <plate><metadata key='plater_id' value='2'/></plate></config>";
        let entries: &[(&str, &[u8])] = &[
            (ROOT, root.as_bytes()),
            ("3D/Objects/a.model", part.as_bytes()),
            (SETTINGS, settings.as_bytes()),
        ];
        let colors = json!([{ "id": 1, "color": "#111111" }, { "id": 2, "color": "#222222" }]);
        let model = read(entries, 1, false, colors.clone()).unwrap();
        assert_eq!(model["meshes"].as_array().unwrap().len(), 2);
        assert_eq!(model["meshes"][0]["positions"].as_array().unwrap().len(), 9, "unused vertex dropped");
        assert_eq!(model["instances"].as_array().unwrap().len(), 2, "only the first copy is on plate 1");
        let moved = json!([2.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 2.0, 21.0, 2.0, 3.0]);
        assert_eq!(model["instances"][0]["matrix"], moved);
        assert_eq!(model["instances"][0]["color"], "#111111");
        assert_eq!(model["instances"][1]["color"], "#222222", "painted faces keep their filament");
        assert_eq!(read(entries, 2, false, colors).unwrap_err().status, 404);
    }

    #[test]
    fn rejects_cycles_bad_indices_and_missing_models() {
        let cycle = b"<model><resources><object id='1'><components><component objectid='1'/></components>\
            </object></resources><build><item objectid='1'/></build></model>";
        assert_eq!(read(&[(ROOT, cycle)], 1, true, json!([])).unwrap_err().status, 422);
        let bad = TRIANGLE.replacen("v3='2'", "v3='7'", 1);
        let bad = format!(
            "<model><resources><object id='1'>{bad}</object></resources><build><item objectid='1'/></build></model>"
        );
        assert_eq!(read(&[(ROOT, bad.as_bytes())], 1, true, json!([])).unwrap_err().status, 422);
        assert_eq!(read(&[("a", b"b")], 1, true, json!([])).unwrap_err().status, 404);
    }

    #[test]
    fn dense_meshes_are_reduced_for_the_browser() {
        let side = 420u32;
        let mut positions = Vec::new();
        let mut indices = Vec::new();
        for y in 0..=side {
            for x in 0..=side {
                positions.extend([x as f32, y as f32, ((x * y) as f32 / 900.0).sin()]);
                if x < side && y < side {
                    let a = y * (side + 1) + x;
                    indices.extend([a, a + 1, a + side + 1, a + 1, a + side + 2, a + side + 1]);
                }
            }
        }
        assert!(indices.len() > PREVIEW_INDICES * 4);
        let mesh = preview_mesh(&positions, indices).unwrap();
        assert!(!mesh.indices.is_empty() && mesh.indices.len() <= PREVIEW_INDICES);
        assert!(mesh.indices.iter().all(|index| (*index as usize) < mesh.positions.len() / 3));
    }

    #[test]
    fn plate_with_many_copies_fits_the_browser_face_budget() {
        use std::fmt::Write as _;

        let side = 140;
        let mut vertices = String::new();
        let mut triangles = String::new();
        for y in 0..=side {
            for x in 0..=side {
                write!(vertices, "<vertex x='{x}' y='{y}' z='0'/>").unwrap();
                if x < side && y < side {
                    let a = y * (side + 1) + x;
                    let (b, c, d) = (a + 1, a + side + 1, a + side + 2);
                    write!(
                        triangles,
                        "<triangle v1='{a}' v2='{b}' v3='{c}'/><triangle v1='{b}' v2='{d}' v3='{c}'/>"
                    )
                    .unwrap();
                }
            }
        }
        let count = 20;
        let build: String = (0..count)
            .map(|copy| format!("<item objectid='1' transform='1 0 0 0 1 0 0 0 1 {copy} 0 0'/>"))
            .collect();
        let root = format!(
            "<model><resources><object id='1'><mesh><vertices>{vertices}</vertices>\
            <triangles>{triangles}</triangles></mesh></object></resources><build>{build}</build></model>"
        );
        let colors = json!([{ "id": 1, "color": "#112233" }]);
        let model = read(&[(ROOT, root.as_bytes())], 1, true, colors).unwrap();
        let instances = model["instances"].as_array().unwrap();
        let meshes = model["meshes"].as_array().unwrap();
        assert_eq!(instances.len(), count);
        assert_eq!(meshes.len(), 1, "copies keep sharing the same geometry");
        for (copy, instance) in instances.iter().enumerate() {
            assert_eq!(instance["mesh"], 0);
            assert_eq!(instance["matrix"][9].as_f64(), Some(copy as f64));
            assert_eq!(instance["color"], "#112233");
        }
        let indices = meshes[0]["indices"].as_array().unwrap();
        let vertices = meshes[0]["positions"].as_array().unwrap().len() / 3;
        assert!(!indices.is_empty() && indices.len() / 3 * count <= 750_000);
        assert!(indices.iter().all(|index| index.as_u64().unwrap() < vertices as u64));
    }

    #[test]
    fn painted_codes_choose_the_dominant_filament() {
        assert_eq!(["", "4", "8", "0C", "zz"].map(painted_filament), [0, 1, 2, 3, 0]);
        // Four children: three with filament 1 and one with filament 2.
        assert_eq!(painted_filament("84443"), 1);
    }
}
