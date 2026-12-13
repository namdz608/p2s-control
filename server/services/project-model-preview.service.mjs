import path from 'node:path/posix';
import { addAbortSignal } from 'node:stream';
import { XMLParser } from 'fast-xml-parser';
import yauzl from 'yauzl';
import { AppError } from '../errors/app-error.mjs';
import { invalidModel, oversizedModel, parsePreviewModel } from './three-mf-preview.mjs';

const rootModel = '3D/3dmodel.model';
const plateSettings = 'Metadata/model_settings.config';
const modelLimit = 512 * 1024 ** 2;
const partLimit = 256 * 1024 ** 2;
const settingsLimit = 1024 ** 2;
const slicerOnlyParts = new Set([
  'support_enforcer',
  'support_blocker',
  'negative_part',
  'modifier',
  'modifier_part',
]);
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

function modelPath(name, reference) {
  return reference ? path.resolve('/', path.dirname(`/${name}`), reference).slice(1) : name;
}

function matrix(value) {
  if (value === undefined) return identity;
  const values = String(value).trim().split(/\s+/).map(Number);
  if (values.length !== 12 || !values.every(Number.isFinite)) throw invalidModel();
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

export async function readPlateModel(file, plate, { onlyPlate, signal, filaments = [] } = {}) {
  let zip;
  try {
    signal?.throwIfAborted();
    zip = await yauzl.openPromise(file, { autoClose: false });
    const entries = new Map();
    for await (const entry of zip.eachEntry()) {
      signal?.throwIfAborted();
      if (entry.fileName === plateSettings || /^3D\/.+\.model$/i.test(entry.fileName))
        entries.set(entry.fileName, entry);
    }

    let total = 0;
    async function open(name, limit) {
      signal?.throwIfAborted();
      const entry = entries.get(name);
      if (!entry) return null;
      total += entry.uncompressedSize;
      if (total > modelLimit || entry.uncompressedSize > limit) throw oversizedModel();
      const stream = await zip.openReadStreamPromise(entry);
      return signal ? addAbortSignal(signal, stream) : stream;
    }

    async function settings() {
      const stream = await open(plateSettings, settingsLimit);
      if (!stream) return null;
      const chunks = [];
      for await (const chunk of stream) chunks.push(chunk);
      const source = Buffer.concat(chunks).toString('utf8');
      if (/<!DOCTYPE|<!ENTITY/i.test(source)) throw invalidModel();
      return parser.parse(source).config;
    }

    const documents = new Map();
    async function model(name) {
      if (documents.has(name)) return documents.get(name);
      const stream = await open(name, partLimit);
      if (!stream) throw invalidModel();
      const document = await parsePreviewModel(stream);
      documents.set(name, document);
      return document;
    }

    if (!entries.has(rootModel)) throw unavailable();
    const { build } = await model(rootModel);
    const config = await settings();
    const items = selectItems(build, config, plate, onlyPlate);
    const colors = new Map(
      filaments
        .filter(({ color }) => /^#[\da-f]{6}$/i.test(color))
        .map(({ id, color }) => [String(id), color]),
    );
    const fallbackColor = colors.size === 1 ? colors.values().next().value : undefined;
    const assignments = new Map(
      array(config?.object).map((object) => [
        object.id,
        {
          extruder: metadata(object, 'extruder'),
          parts: new Map(array(object.part).map((part) => [part.id, part])),
        },
      ]),
    );
    const meshes = [];
    const instances = [];
    const meshIds = new Map();
    const ancestors = new Set();
    let renderedFaces = 0;
    let visitedObjects = 0;

    async function addObject(name, id, transform, assignment) {
      signal?.throwIfAborted();
      const part = assignment?.parts.get(id);
      if (slicerOnlyParts.has(part?.subtype)) return;
      if (++visitedObjects > 20_000) throw oversizedModel();
      const key = `${name}:${id}`;
      if (ancestors.has(key) || ancestors.size >= 32 || !transform.every(Number.isFinite))
        throw invalidModel();
      const object = (await model(name)).objects.get(id);
      if (!object) throw invalidModel();
      if (object.meshes) {
        if (!meshIds.has(key)) {
          meshIds.set(key, meshes.length);
          for (const { geometry } of object.meshes) meshes.push(geometry);
        }
        const start = meshIds.get(key);
        const partColor =
          colors.get(metadata(part, 'extruder')) ?? colors.get(assignment?.extruder);
        for (const [index, { filament, geometry }] of object.meshes.entries()) {
          renderedFaces += geometry.indices.length / 3;
          if (instances.length >= 2000 || renderedFaces > 750_000) throw oversizedModel();
          const color = colors.get(String(filament)) ?? partColor ?? fallbackColor;
          instances.push({ mesh: start + index, matrix: transform, ...(color && { color }) });
        }
      } else {
        ancestors.add(key);
        for (const component of object.components) {
          const target = modelPath(name, component.path);
          await addObject(
            target,
            component.objectid,
            multiply(transform, matrix(component.transform)),
            assignment,
          );
        }
        ancestors.delete(key);
      }
    }

    for (const item of items) {
      if (item.printable === '0' || item.printable === 'false') continue;
      const name = modelPath(rootModel, item.path);
      await addObject(name, item.objectid, matrix(item.transform), assignments.get(item.objectid));
    }
    if (!instances.length) throw unavailable();
    return {
      meshes: meshes.map(({ positions, indices }) => ({
        positions: Array.from(positions),
        indices: Array.from(indices),
      })),
      instances,
    };
  } catch (error) {
    if (signal?.aborted || error instanceof AppError) throw error;
    throw invalidModel();
  } finally {
    zip?.close();
  }
}
