import { MeshoptSimplifier } from 'meshoptimizer';
import { SaxesParser } from 'saxes';
import { AppError } from '../errors/app-error.mjs';

const maxSourceValues = 9_000_000;
const maxPreviewIndices = 65_000 * 3;

export const invalidModel = () => new AppError('Không đọc được mô hình 3D trong tệp in.', 422);
export const oversizedModel = () =>
  new AppError('Mô hình quá lớn để xem 3D trong trình duyệt.', 422);

class Triples {
  constructor(ArrayType) {
    this.values = new ArrayType(3072);
    this.length = 0;
  }

  push(a, b, c) {
    const offset = this.length;
    if (offset + 3 > this.values.length) {
      if (offset + 3 > maxSourceValues) throw oversizedModel();
      const expanded = new this.values.constructor(
        Math.min(this.values.length * 2, maxSourceValues),
      );
      expanded.set(this.values);
      this.values = expanded;
    }
    this.values[offset] = a;
    this.values[offset + 1] = b;
    this.values[offset + 2] = c;
    this.length += 3;
  }

  view() {
    return this.values.subarray(0, this.length);
  }
}

function compactGeometry(positions, indices) {
  const [remap, used] = MeshoptSimplifier.compactMesh(indices);
  const compacted = new Float32Array(used * 3);
  for (let vertex = 0; vertex < remap.length; vertex++) {
    const target = remap[vertex];
    if (target >= used) continue;
    compacted[target * 3] = positions[vertex * 3];
    compacted[target * 3 + 1] = positions[vertex * 3 + 1];
    compacted[target * 3 + 2] = positions[vertex * 3 + 2];
  }
  return { positions: compacted, indices };
}

function previewGeometry(positions, indices) {
  const vertexCount = positions.length / 3;
  if (!vertexCount || !indices.length || indices.some((index) => index >= vertexCount))
    throw invalidModel();
  if (indices.length <= maxPreviewIndices) {
    return vertexCount > indices.length
      ? compactGeometry(positions, indices.slice())
      : { positions: positions.slice(), indices: indices.slice() };
  }

  // Limit the input to the topology-aware pass, which allocates working memory
  // per vertex and triangle. The first pass only runs on very dense parts.
  if (indices.length > maxPreviewIndices * 4) {
    const [coarse] = MeshoptSimplifier.simplifySloppy(
      indices,
      positions,
      3,
      null,
      maxPreviewIndices * 3,
      1,
    );
    if (!coarse.length || coarse.length > maxPreviewIndices * 4) throw oversizedModel();
    ({ positions, indices } = compactGeometry(positions, coarse));
  }

  const reduced = simplifyGeometry(positions, indices, maxPreviewIndices);
  if (!reduced.length || reduced.length > maxPreviewIndices) throw oversizedModel();
  return compactGeometry(positions, reduced);
}

function simplifyGeometry(positions, indices, target) {
  const [reduced] = MeshoptSimplifier.simplify(indices, positions, 3, target, 0.01);
  if (reduced.length > target) {
    return MeshoptSimplifier.simplifySloppy(indices, positions, 3, null, target, 1)[0];
  }
  return reduced;
}

export function reducePreviewGeometry(mesh, faces) {
  const { positions, indices } = mesh;
  if (faces * 3 >= indices.length) return mesh;
  let reduced = simplifyGeometry(positions, indices, faces * 3);
  if (!reduced.length || reduced.length > faces * 3) {
    // Retain representative source faces when a tight target defeats simplification.
    reduced = new Uint32Array(faces * 3);
    for (let face = 0; face < faces; face++) {
      const start = Math.floor((face * indices.length) / 3 / faces) * 3;
      reduced.set(indices.subarray(start, start + 3), face * 3);
    }
  }
  return compactGeometry(positions, reduced);
}

const localName = (name) => name.slice(name.lastIndexOf(':') + 1);
const reference = (attributes) => ({
  objectid: attributes.objectid,
  transform: attributes.transform,
  path:
    attributes.path ?? Object.entries(attributes).find(([name]) => localName(name) === 'path')?.[1],
});

function paintedFilament(code) {
  if (!code || code.length > 1024) return 0;
  if (code === '4') return 1;
  if (code === '8') return 2;
  const weights = new Map();
  const leaves = [1];
  let offset = code.length - 1;
  while (leaves.length && offset >= 0) {
    const weight = leaves.pop();
    const value = Number.parseInt(code[offset--], 16);
    if (!Number.isInteger(value)) return 0;
    const splits = value & 3;
    if (splits) {
      for (let child = 0; child <= splits; child++) leaves.push(weight / (splits + 1));
      continue;
    }
    let filament = value >> 2;
    if (filament === 3) {
      let extra;
      do {
        extra = Number.parseInt(code[offset--], 16);
        if (!Number.isInteger(extra)) return 0;
        filament += extra;
      } while (extra === 15 && filament <= 64);
    }
    if (filament > 64) return 0;
    weights.set(filament, (weights.get(filament) ?? 0) + weight);
  }
  if (leaves.length || offset !== -1) return 0;
  let dominant = 0;
  let largest = 0;
  for (const [filament, weight] of weights) {
    if (weight > largest) [dominant, largest] = [filament, weight];
  }
  return dominant;
}

// Keep only typed vertex and index buffers for the current mesh. XML for some
// 3MF parts is larger than the server can safely hold as a tree of JS objects.
export async function parsePreviewModel(stream) {
  await MeshoptSimplifier.ready;
  const tags = [];
  const objects = new Map();
  const build = [];
  let currentObject;
  let positions;
  let groups;
  let triangleCount = 0;
  let model = false;
  let storedValues = 0;
  const parser = new SaxesParser();
  parser.on('doctype', () => {
    throw invalidModel();
  });
  parser.on('opentag', ({ name: qualified, attributes }) => {
    const name = localName(qualified);
    const parent = tags.at(-1);
    tags.push(name);
    if (tags.length > 32) throw invalidModel();
    switch (name) {
      case 'model':
        if (tags.length === 1) model = true;
        break;
      case 'object':
        if (parent !== 'resources') break;
        if (objects.size >= 20_000) throw oversizedModel();
        currentObject = { components: [] };
        objects.set(attributes.id, currentObject);
        break;
      case 'component':
        if (currentObject && parent === 'components') {
          if (currentObject.components.length >= 20_000) throw oversizedModel();
          currentObject.components.push(reference(attributes));
        }
        break;
      case 'item':
        if (parent === 'build') {
          if (build.length >= 20_000) throw oversizedModel();
          build.push({ ...reference(attributes), printable: attributes.printable });
        }
        break;
      case 'mesh':
        if (!currentObject || parent !== 'object') break;
        positions = new Triples(Float32Array);
        groups = new Map();
        triangleCount = 0;
        break;
      case 'vertex': {
        if (!positions || parent !== 'vertices') break;
        const x = Math.fround(Number(attributes.x));
        const y = Math.fround(Number(attributes.y));
        const z = Math.fround(Number(attributes.z));
        if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(z)) throw invalidModel();
        positions.push(x, y, z);
        break;
      }
      case 'triangle': {
        if (!groups || parent !== 'triangles') break;
        if (++triangleCount > maxSourceValues / 3) throw oversizedModel();
        const a = Number(attributes.v1);
        const b = Number(attributes.v2);
        const c = Number(attributes.v3);
        if (
          !Number.isInteger(a) ||
          !Number.isInteger(b) ||
          !Number.isInteger(c) ||
          Math.min(a, b, c) < 0 ||
          Math.max(a, b, c) >= maxSourceValues / 3
        )
          throw invalidModel();
        const filament = paintedFilament(attributes.paint_color);
        let indices = groups.get(filament);
        if (!indices) groups.set(filament, (indices = new Triples(Uint32Array)));
        indices.push(a, b, c);
        break;
      }
    }
  });
  parser.on('closetag', () => {
    const name = tags.pop();
    if (name === 'mesh' && tags.at(-1) === 'object' && positions) {
      if (!triangleCount) throw invalidModel();
      currentObject.meshes = [];
      for (const [filament, indices] of groups) {
        const geometry = previewGeometry(positions.view(), indices.view());
        storedValues += geometry.positions.length + geometry.indices.length;
        if (storedValues > maxSourceValues) throw oversizedModel();
        currentObject.meshes.push({ filament, geometry });
      }
      positions = groups = undefined;
    }
    if (name === 'object' && tags.at(-1) === 'resources') currentObject = undefined;
  });

  for await (const chunk of stream.setEncoding('utf8')) parser.write(chunk);
  parser.close();
  if (!model) throw invalidModel();
  return { build, objects };
}
