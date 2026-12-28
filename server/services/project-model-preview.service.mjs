import path from 'node:path/posix';
import { addAbortSignal } from 'node:stream';
import { XMLParser } from 'fast-xml-parser';
import yauzl from 'yauzl';
import { AppError } from '../errors/app-error.mjs';
import {
  invalidModel,
  oversizedModel,
  parsePreviewModel,
  reducePreviewGeometry,
} from './three-mf-preview.mjs';

const rootModel = '3D/3dmodel.model';
const plateSettings = 'Metadata/model_settings.config';
const assemblyModel = 'Metadata/assembly_model.json';
const modelLimit = 512 * 1024 ** 2;
const partLimit = 256 * 1024 ** 2;
const settingsLimit = 1024 ** 2;
const faceLimit = 750_000;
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
export const assemblyUnavailable = () =>
  new AppError('Tệp chưa lưu đủ vị trí lắp ráp để xem mô hình hoàn chỉnh.', 404);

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

function* buildInstances(build) {
  const occurrences = new Map();
  for (const item of build) {
    const index = occurrences.get(item.objectid) ?? 0;
    occurrences.set(item.objectid, index + 1);
    if (item.printable !== '0' && item.printable !== 'false') yield [item, index];
  }
}

function plateItems(build, settings, plate, onlyPlate) {
  const plates = array(settings?.plate);
  const selected = plates.find((item) => Number(metadata(item, 'plater_id')) === plate);
  const members = new Set(
    array(selected?.model_instance).map(
      (item) => `${metadata(item, 'object_id')}:${metadata(item, 'instance_id')}`,
    ),
  );
  const all = !members.size && onlyPlate && plates.length <= 1;
  const items = [];
  for (const [item, index] of buildInstances(build)) {
    if (all || members.has(`${item.objectid}:${index}`)) {
      items.push({ item, transform: matrix(item.transform) });
    }
  }
  return items;
}

function assemblyItems(build, settings) {
  const instances = new Map();
  const volumes = new Map();
  for (const entry of array(settings?.assemble?.assemble_item)) {
    if (entry.object_id === undefined || entry.transform === undefined) throw invalidModel();
    const transform = matrix(entry.transform);
    if (entry.volume_id !== undefined) {
      if (!/^\d+$/.test(entry.volume_id)) throw invalidModel();
      if (!volumes.has(entry.object_id)) volumes.set(entry.object_id, new Map());
      volumes.get(entry.object_id).set(Number(entry.volume_id), transform);
    } else {
      if (!/^\d+$/.test(entry.instance_id)) throw invalidModel();
      instances.set(`${entry.object_id}:${Number(entry.instance_id)}`, transform);
    }
  }
  const items = [];
  // `offset` is used for the exploded view. The assembled position is in `transform`.
  for (const [item, index] of buildInstances(build)) {
    const transform = instances.get(`${item.objectid}:${index}`);
    if (!transform) throw assemblyUnavailable();
    items.push({ item, transform, volumes: volumes.get(item.objectid) });
  }
  return items;
}

// The slicer numbers volumes by breadth-first order of the leaf meshes.
async function leafVolumes(name, id, model) {
  const queue = [{ name, id, local: identity, depth: 0 }];
  const leaves = [];
  for (const entry of queue) {
    if (entry.depth >= 32) throw invalidModel();
    const object = (await model(entry.name)).objects.get(entry.id);
    if (!object) throw invalidModel();
    if (object.meshes) {
      leaves.push(entry);
      continue;
    }
    if (queue.length + object.components.length > 20_000) throw oversizedModel();
    for (const component of object.components) {
      queue.push({
        name: modelPath(entry.name, component.path),
        id: component.objectid,
        local: multiply(entry.local, matrix(component.transform)),
        depth: entry.depth + 1,
      });
    }
  }
  return leaves;
}

function assemblyMatrix(node) {
  const values = node.assemble_transform;
  if (!Array.isArray(values) || values.length !== 16 || !values.every(Number.isFinite))
    throw invalidModel();
  return [0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11].map((index) => values[index]);
}

async function* independentAssemblyItems(build, settings, graph, model) {
  if (graph?.version !== 1 || !Array.isArray(graph.nodes)) throw invalidModel();
  const items = new Map(build.map((item) => [item.objectid, item]));
  const sources = new Map();
  for (const object of array(settings?.object)) {
    const item = items.get(object.id);
    const parts = array(object.part);
    if (!item || !parts.some(({ uuid }) => uuid)) continue;
    const volumes = await leafVolumes(modelPath(rootModel, item.path), item.objectid, model);
    for (const [index, volume] of volumes.entries()) {
      const part =
        parts[index]?.id === volume.id ? parts[index] : parts.find(({ id }) => id === volume.id);
      if (part?.uuid && !sources.has(part.uuid)) {
        sources.set(part.uuid, { ...volume, owner: item.objectid, part });
      }
    }
  }
  for (const group of graph.nodes) {
    if (!Array.isArray(group.nodes)) throw invalidModel();
    const leaves = [];
    for (const leaf of group.nodes) {
      if (typeof leaf.volume !== 'string') throw invalidModel();
      const source = sources.get(leaf.volume);
      // Bambu Studio drops references to parts that have since been removed.
      if (source) leaves.push({ ...source, local: assemblyMatrix(leaf) });
    }
    if (!leaves.length) continue;
    const parents = Array.isArray(group.instances)
      ? group.instances.length
        ? group.instances.map(assemblyMatrix)
        : [identity]
      : [assemblyMatrix(group)];
    for (const parent of parents) {
      for (const leaf of leaves) yield { ...leaf, transform: multiply(parent, leaf.local) };
    }
  }
}

export async function readPlateModel(file, plate, { onlyPlate, signal, filaments = [] } = {}) {
  const assembly = plate === 'assembly';
  const missing = assembly ? assemblyUnavailable : unavailable;
  let zip;
  try {
    signal?.throwIfAborted();
    zip = await yauzl.openPromise(file, { autoClose: false });
    const entries = new Map();
    for await (const entry of zip.eachEntry()) {
      signal?.throwIfAborted();
      if (
        [plateSettings, assemblyModel].includes(entry.fileName) ||
        /^3D\/.+\.model$/i.test(entry.fileName)
      )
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

    async function readText(name) {
      const stream = await open(name, settingsLimit);
      if (!stream) return null;
      const chunks = [];
      for await (const chunk of stream) chunks.push(chunk);
      return Buffer.concat(chunks).toString('utf8');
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

    if (!entries.has(rootModel)) throw missing();
    const { build } = await model(rootModel);
    const settings = await readText(plateSettings);
    if (/<!DOCTYPE|<!ENTITY/i.test(settings)) throw invalidModel();
    const config = settings && parser.parse(settings).config;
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

    async function addObject(name, id, transform, assignment, part = assignment?.parts.get(id)) {
      signal?.throwIfAborted();
      if (++visitedObjects > 20_000) throw oversizedModel();
      if (slicerOnlyParts.has(part?.subtype)) return;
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
          if (instances.length >= 2000) throw oversizedModel();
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

    if (assembly && entries.has(assemblyModel)) {
      const graph = JSON.parse(await readText(assemblyModel));
      for await (const { name, id, owner, part, transform } of independentAssemblyItems(
        build,
        config,
        graph,
        model,
      )) {
        await addObject(name, id, transform, assignments.get(owner), part);
      }
    } else {
      const items = assembly
        ? assemblyItems(build, config)
        : plateItems(build, config, plate, onlyPlate);
      for (const { item, transform, volumes } of items) {
        const name = modelPath(rootModel, item.path);
        const assignment = assignments.get(item.objectid);
        if (volumes) {
          const leaves = await leafVolumes(name, item.objectid, model);
          for (const [index, leaf] of leaves.entries()) {
            const local = volumes.get(index) ?? leaf.local;
            await addObject(leaf.name, leaf.id, multiply(transform, local), assignment);
          }
        } else {
          await addObject(name, item.objectid, transform, assignment);
        }
      }
    }
    if (!instances.length) throw missing();
    // Each instance counts toward the limit, even when it shares a mesh with a copy.
    const reduction = (faceLimit - instances.length) / (renderedFaces - instances.length);
    return {
      meshes: meshes.map((mesh) => {
        const faces = mesh.indices.length / 3;
        const { positions, indices } =
          renderedFaces > faceLimit
            ? reducePreviewGeometry(mesh, 1 + Math.floor((faces - 1) * reduction))
            : mesh;
        return { positions: Array.from(positions), indices: Array.from(indices) };
      }),
      instances,
    };
  } catch (error) {
    if (signal?.aborted || error instanceof AppError) throw error;
    throw invalidModel();
  } finally {
    zip?.close();
  }
}
