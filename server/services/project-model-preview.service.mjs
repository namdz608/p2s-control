import path from 'node:path/posix';
import { XMLParser } from 'fast-xml-parser';
import yauzl from 'yauzl';
import { AppError } from '../errors/app-error.mjs';

const rootModel = '3D/3dmodel.model';
const plateSettings = 'Metadata/model_settings.config';
const modelLimit = 32 * 1024 ** 2;
const identity = [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
const array = (value) => (Array.isArray(value) ? value : value ? [value] : []);
const parser = new XMLParser({
  ignoreAttributes: false,
  attributeNamePrefix: '',
  removeNSPrefix: true,
  parseTagValue: false,
  processEntities: false,
});

const unavailable = () => new AppError('Tệp không có mô hình 3D cho plate này.', 404);
const invalid = () => new AppError('Không đọc được mô hình 3D trong tệp in.', 422);
const tooLarge = () => new AppError('Mô hình quá lớn để xem 3D trong trình duyệt.', 422);

function modelPath(name, reference) {
  return reference ? path.resolve('/', path.dirname(`/${name}`), reference).slice(1) : name;
}

function matrix(value) {
  if (value === undefined) return identity;
  const values = String(value).trim().split(/\s+/).map(Number);
  if (values.length !== 12 || !values.every(Number.isFinite)) throw invalid();
  return values;
}

// 3MF stores the three basis vectors followed by translation.
function multiply(parent, child) {
  return child.map((_, index) => {
    const row = index % 3;
    const column = index - row;
    return (
      parent[row] * child[column] +
      parent[row + 3] * child[column + 1] +
      parent[row + 6] * child[column + 2] +
      (column === 9 ? parent[index] : 0)
    );
  });
}

function metadata(element, key) {
  return array(element?.metadata).find((item) => item.key === key)?.value;
}

function selectItems(build, settings, plate, onlyPlate) {
  const plates = array(settings?.plate);
  const selected = plates.find((item) => Number(metadata(item, 'plater_id')) === plate);
  const members = new Set(
    array(selected?.model_instance).map(
      (item) => `${metadata(item, 'object_id')}:${metadata(item, 'instance_id')}`,
    ),
  );
  if (!members.size && onlyPlate && plates.length <= 1) return build;

  const occurrences = new Map();
  return build.filter((item) => {
    const index = occurrences.get(item.objectid) ?? 0;
    occurrences.set(item.objectid, index + 1);
    return members.has(`${item.objectid}:${index}`);
  });
}

function geometry(mesh) {
  const vertices = array(mesh.vertices?.vertex);
  const faces = array(mesh.triangles?.triangle);
  if (!vertices.length || !faces.length) throw invalid();
  const positions = vertices.flatMap((vertex) => [
    Number(vertex.x),
    Number(vertex.y),
    Number(vertex.z),
  ]);
  const indices = faces.flatMap((face) => [Number(face.v1), Number(face.v2), Number(face.v3)]);
  if (
    !positions.every((value) => Number.isFinite(Math.fround(value))) ||
    !indices.every((index) => Number.isInteger(index) && index >= 0 && index < vertices.length)
  )
    throw invalid();
  return { positions, indices };
}

export async function readPlateModel(file, plate, onlyPlate) {
  let zip;
  try {
    zip = await yauzl.openPromise(file, { autoClose: false });
    const entries = new Map();
    for await (const entry of zip.eachEntry()) {
      if (entry.fileName === plateSettings || /^3D\/.+\.model$/i.test(entry.fileName))
        entries.set(entry.fileName, entry);
    }

    let total = 0;
    async function xml(name) {
      const entry = entries.get(name);
      if (!entry) return null;
      total += entry.uncompressedSize;
      if (total > modelLimit) throw tooLarge();
      const chunks = [];
      for await (const chunk of await zip.openReadStreamPromise(entry)) chunks.push(chunk);
      const source = Buffer.concat(chunks).toString('utf8');
      if (/<!DOCTYPE|<!ENTITY/i.test(source)) throw invalid();
      return parser.parse(source);
    }

    const documents = new Map();
    async function model(name) {
      if (documents.has(name)) return documents.get(name);
      const root = (await xml(name))?.model;
      if (!root) throw invalid();
      const document = {
        root,
        objects: new Map(array(root.resources?.object).map((object) => [object.id, object])),
      };
      documents.set(name, document);
      return document;
    }

    if (!entries.has(rootModel)) throw unavailable();
    const { root } = await model(rootModel);
    const settings = (await xml(plateSettings))?.config;
    const items = selectItems(array(root.build?.item), settings, plate, onlyPlate);
    const meshes = [];
    const instances = [];
    const meshIds = new Map();
    const ancestors = new Set();
    let renderedFaces = 0;
    let visitedObjects = 0;

    async function addObject(name, id, transform) {
      if (++visitedObjects > 20_000) throw tooLarge();
      const key = `${name}:${id}`;
      if (ancestors.has(key) || ancestors.size >= 32 || !transform.every(Number.isFinite))
        throw invalid();
      const object = (await model(name)).objects.get(id);
      if (!object) throw invalid();
      if (object.mesh) {
        if (!meshIds.has(key)) {
          meshIds.set(key, meshes.length);
          meshes.push(geometry(object.mesh));
        }
        const mesh = meshIds.get(key);
        renderedFaces += meshes[mesh].indices.length / 3;
        if (instances.length >= 2000 || renderedFaces > 750_000) throw tooLarge();
        instances.push({ mesh, matrix: transform });
      } else {
        ancestors.add(key);
        for (const component of array(object.components?.component)) {
          const target = modelPath(name, component.path);
          await addObject(
            target,
            component.objectid,
            multiply(transform, matrix(component.transform)),
          );
        }
        ancestors.delete(key);
      }
    }

    for (const item of items) {
      if (item.printable === '0' || item.printable === 'false') continue;
      const name = modelPath(rootModel, item.path);
      await addObject(name, item.objectid, matrix(item.transform));
    }
    if (!instances.length) throw unavailable();
    return { meshes, instances };
  } catch (error) {
    throw error instanceof AppError ? error : invalid();
  } finally {
    zip?.close();
  }
}
