import { createHash } from 'node:crypto';
import { createWriteStream, openAsBlob } from 'node:fs';
import { rename, rm } from 'node:fs/promises';
import { Readable, Writable } from 'node:stream';
import { finished } from 'node:stream/promises';
import { Uint8ArrayReader, ZipWriter } from '@zip.js/zip.js';
import yauzl from 'yauzl';
import { AppError } from '../errors/app-error.mjs';

const plateName = /^Metadata\/plate_[1-9]\d{0,2}\.gcode$/;
const settingsName = 'Metadata/project_settings.config';
const firstLayer =
  /^[ \t]*;[ \t]*(?:CHANGE_LAYER|LAYER_CHANGE|BEFORE_LAYER_CHANGE|LAYER[ \t]*:[ \t]*0)\b/i;
const templateKey = /^[ \t]*;[ \t]*machine_start_gcode[ \t]*=[ \t]*/i;
const maxMetadataBytes = 1024 * 1024;
const maxPrimeCommands = 4096;
const semicolon = Buffer.from(';');

function commentPrimeLine(text) {
  // P2S uses G130 to draw the startup prime line. Leave wipes, calibration and print moves intact.
  return text.replace(/^([ \t]*)(G130)\b(?!\.)/gim, '$1;$2');
}

async function planPlate(zip, entry) {
  const positions = [];
  let pending = '';
  let offset = 0;
  const scanLine = (line) => {
    if (firstLayer.test(line)) return false;
    const command = /^([ \t]*)G130\b(?!\.)/i.exec(line);
    if (command) positions.push(offset + command[1].length);
    const key = templateKey.exec(line);
    if (key) {
      const template = line.slice(key[0].length);
      for (const match of template.matchAll(/(^|\\n)([ \t]*)G130\b(?!\.)/gi))
        positions.push(offset + key[0].length + match.index + match[1].length + match[2].length);
    }
    if (positions.length > maxPrimeCommands)
      throw new AppError('Tệp có quá nhiều lệnh Prime Line trên một plate.');
    offset += line.length + 1;
    return true;
  };
  for await (const chunk of await zip.openReadStreamPromise(entry)) {
    // Latin-1 keeps character indexes equal to the original byte offsets.
    const lines = (pending + chunk.toString('latin1')).split('\n');
    pending = lines.pop();
    for (const line of lines) {
      if (!scanLine(line)) return positions;
    }
    if (pending.length > maxMetadataBytes)
      throw new AppError('Dòng G-code khởi động dài quá giới hạn để xử lý Prime Line.');
  }
  scanLine(pending);
  return positions;
}

async function planSettings(zip, entry) {
  if (entry.uncompressedSize > maxMetadataBytes) return null;
  const chunks = [];
  for await (const chunk of await zip.openReadStreamPromise(entry)) chunks.push(chunk);
  let settings;
  try {
    settings = JSON.parse(Buffer.concat(chunks));
  } catch {
    return null;
  }
  if (typeof settings?.machine_start_gcode !== 'string') return null;
  const updated = commentPrimeLine(settings.machine_start_gcode);
  if (updated === settings.machine_start_gcode) return null;
  return Buffer.from(JSON.stringify({ ...settings, machine_start_gcode: updated }));
}

async function* rewritePlate(input, positions, checksum) {
  let offset = 0;
  let index = 0;
  for await (const chunk of input) {
    let start = 0;
    while (positions[index] < offset + chunk.length) {
      const end = positions[index++] - offset;
      const original = chunk.subarray(start, end);
      checksum.update(original);
      if (original.length) yield original;
      checksum.update(semicolon);
      yield semicolon;
      start = end;
    }
    offset += chunk.length;
    const original = chunk.subarray(start);
    checksum.update(original);
    if (original.length) yield original;
  }
}

function entryOptions(entry) {
  return {
    lastModDate: entry.getLastModDate(),
    externalFileAttributes: entry.externalFileAttributes,
  };
}

function diskBuffer(file) {
  let reader;
  return {
    writable: Writable.toWeb(createWriteStream(file, { mode: 0o600 })),
    readable: new ReadableStream(
      {
        async pull(controller) {
          reader ??= (await openAsBlob(file)).stream().getReader();
          const { done, value } = await reader.read();
          if (done) controller.close();
          else controller.enqueue(value);
        },
        cancel(reason) {
          return reader?.cancel(reason);
        },
      },
      { highWaterMark: 0 },
    ),
  };
}

async function copyEntry(zip, writer, entry) {
  if (entry.fileName.endsWith('/')) {
    await writer.add(entry.fileName, undefined, { ...entryOptions(entry), directory: true });
    return;
  }
  const input = await zip.openReadStreamPromise(
    entry,
    entry.compressionMethod === 0 ? undefined : { decompress: false },
  );
  await writer.add(entry.fileName, Readable.toWeb(input), {
    ...entryOptions(entry),
    passThrough: true,
    compressionMethod: entry.compressionMethod,
    uncompressedSize: entry.uncompressedSize,
    signature: entry.crc32,
  });
}

export async function disablePrimeLine(file) {
  const zip = await yauzl.openPromise(file, { autoClose: false });
  const outputPath = `${file}.prime-line`;
  const bufferPath = `${outputPath}.entry`;
  let output;
  try {
    const entries = [];
    const plates = new Map();
    let settings;
    for await (const entry of zip.eachEntry()) {
      entries.push(entry);
      if (plateName.test(entry.fileName)) {
        const plan = await planPlate(zip, entry);
        if (plan.length) plates.set(entry.fileName, plan);
      } else if (entry.fileName === settingsName) {
        settings = await planSettings(zip, entry);
      }
    }
    if (!plates.size && !settings) return;

    output = createWriteStream(outputPath, { flags: 'wx', mode: 0o600 });
    // Match Bambu's ZIP layout, with the sizes and CRC in each local header.
    const writer = new ZipWriter(Writable.toWeb(output), {
      zip64: false,
      dataDescriptor: false,
      useWebWorkers: false,
      createTempStream: () => diskBuffer(bufferPath),
    });
    const checksums = new Map();
    for (const entry of entries) {
      const name = entry.fileName;
      const plan = plates.get(name);
      if (plan) {
        const hash = createHash('md5');
        const input = await zip.openReadStreamPromise(entry);
        const stream = Readable.from(rewritePlate(input, plan, hash), { objectMode: false });
        await writer.add(
          name,
          { readable: Readable.toWeb(stream), size: entry.uncompressedSize + plan.length },
          entryOptions(entry),
        );
        checksums.set(`${name}.md5`, hash.digest('hex').toUpperCase());
      } else if (name === settingsName && settings) {
        await writer.add(name, new Uint8ArrayReader(settings), entryOptions(entry));
      } else if (!name.endsWith('.md5') || !plates.has(name.slice(0, -4))) {
        await copyEntry(zip, writer, entry);
      }
    }
    for (const [name, checksum] of checksums) {
      await writer.add(name, new Uint8ArrayReader(Buffer.from(checksum)));
    }
    await writer.close();
    await finished(output);
    await rename(outputPath, file);
  } finally {
    zip.close();
    if (output) {
      output.destroy();
      await finished(output).catch(() => {});
      await Promise.all([rm(outputPath, { force: true }), rm(bufferPath, { force: true })]);
    }
  }
}
