import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdtemp, rm } from 'node:fs/promises';
import path from 'node:path';
import { tmpdir } from 'node:os';
import yauzl from 'yauzl';
import yazl from 'yazl';
import { ConfigStore } from '../server/models/printer-config.model.mjs';
import { ProjectService } from '../server/services/project.service.mjs';
import { createApp } from '../server/app.mjs';

async function slicedFile(priming = false) {
  const zip = new yazl.ZipFile();
  const start = 'G90\r\n  G130 O0 X100 Y-0.2 Z0.6 F4.36 L40 E12 D4\r\n';
  const template = 'G90\n  G130 O0 X100 Y-0.4 Z0.8 F2 L40 E20 D5\n';
  for (const number of priming ? [1, 3] : [1]) {
    const gcode = priming
      ? Buffer.from(
          `; machine_start_gcode = ${template.replaceAll('\n', '\\n')}\r\n` +
            start +
            '; CHANGE_LAYER\r\n; FEATURE: Brim\r\nG1 X12 Y10 E0.2\r\nG130 O0 X1 Y1 E3\r\n',
        )
      : Buffer.from('G90\n');
    const name = `Metadata/plate_${number}.gcode`;
    zip.addBuffer(gcode, name);
    if (priming)
      zip.addBuffer(
        Buffer.from(createHash('md5').update(gcode).digest('hex').toUpperCase()),
        `${name}.md5`,
      );
  }
  if (priming) {
    zip.addBuffer(
      Buffer.from(JSON.stringify({ machine_start_gcode: template, brim_width: '5' })),
      'Metadata/project_settings.config',
    );
    zip.addBuffer(Buffer.from([0, 255, 10, 128]), '3D/3dmodel.model');
  }
  zip.addBuffer(
    Buffer.from(
      `<config>${(priming ? [1, 3] : [1]).map((number) => `<plate><metadata key="index" value="${number}"/><filament id="1" type="PLA" color="#FFFFFF"/></plate>`).join('')}</config>`,
    ),
    'Metadata/slice_info.config',
  );
  const chunks = [];
  const done = new Promise((resolve, reject) => {
    zip.outputStream.on('data', (chunk) => chunks.push(chunk));
    zip.outputStream.on('end', () => resolve(Buffer.concat(chunks)));
    zip.outputStream.on('error', reject);
  });
  zip.end();
  return done;
}

async function readArchive(buffer) {
  const zip = await yauzl.fromBufferPromise(buffer);
  const files = new Map();
  try {
    for await (const entry of zip.eachEntry()) {
      const chunks = [];
      for await (const chunk of await zip.openReadStreamPromise(entry)) chunks.push(chunk);
      files.set(entry.fileName, Buffer.concat(chunks));
    }
  } finally {
    zip.close();
  }
  return files;
}

async function fixture(t) {
  const directory = await mkdtemp(path.join(tmpdir(), 'p2s-download-'));
  const config = await ConfigStore.open(directory);
  const printer = { snapshot: () => ({}), event() {} };
  const projects = await ProjectService.open(directory, printer, config);
  const server = createApp({
    config,
    printer,
    projects,
    password: 'download-test-password',
  }).listen(0, '127.0.0.1');
  await new Promise((resolve) => server.once('listening', resolve));
  t.after(async () => {
    projects.queue.cancel();
    await new Promise((resolve) => server.close(resolve));
    await rm(directory, { recursive: true, force: true });
  });
  const origin = `http://127.0.0.1:${server.address().port}`;
  let cookie = '';
  const request = (url, method = 'GET', body, extraHeaders = {}) =>
    fetch(`${origin}${url}`, {
      method,
      headers: {
        origin,
        cookie,
        ...(body === undefined ? {} : { 'content-type': 'application/json' }),
        ...extraHeaders,
      },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    });
  const login = await fetch(`${origin}/api/v1/auth/login`, {
    method: 'POST',
    headers: { origin, 'content-type': 'application/json' },
    body: JSON.stringify({ password: 'download-test-password' }),
  });
  cookie = login.headers.get('set-cookie').split(';')[0];
  return { origin, request, cookie, projects };
}

test('authenticated user can download a print file as an attachment named after the project', async (t) => {
  const f = await fixture(t);
  const contents = await slicedFile();
  const form = new FormData();
  form.append('file', new Blob([contents]), 'Batman-Head.gcode.3mf');
  const created = await fetch(`${f.origin}/api/v1/projects`, {
    method: 'POST',
    headers: { origin: f.origin, cookie: f.cookie },
    body: form,
  });
  assert.equal(created.status, 201);
  const project = await created.json();

  const download = await f.request(`/api/v1/projects/${project.id}/file`);
  assert.equal(download.status, 200);
  assert.match(download.headers.get('content-disposition') || '', /^attachment/);
  assert.match(download.headers.get('content-disposition') || '', /Batman-Head\.gcode\.3mf/);
  assert.deepEqual(Buffer.from(await download.arrayBuffer()), contents);

  assert.equal((await f.request(`/api/v1/projects/${'0'.repeat(32)}/file`)).status, 404);
  assert.equal((await f.request('/api/v1/projects/%2e%2e%2fsecret/file')).status, 404);
});

test('print file download requires login', async (t) => {
  const f = await fixture(t);
  const contents = await slicedFile();
  const form = new FormData();
  form.append('file', new Blob([contents]), 'part.gcode.3mf');
  const created = await fetch(`${f.origin}/api/v1/projects`, {
    method: 'POST',
    headers: { origin: f.origin, cookie: f.cookie },
    body: form,
  });
  const project = await created.json();
  await f.request('/api/v1/auth/logout', 'POST', {});
  assert.equal((await f.request(`/api/v1/projects/${project.id}/file`)).status, 401);
});

test('uploads disable the P2S start line on every plate and update the checksums', async (t) => {
  const f = await fixture(t);
  const input = await slicedFile(true);
  const original = await readArchive(input);
  const form = new FormData();
  form.append('file', new Blob([input]), 'multi-plate.gcode.3mf');
  const created = await fetch(`${f.origin}/api/v1/projects`, {
    method: 'POST',
    headers: { origin: f.origin, cookie: f.cookie },
    body: form,
  });
  assert.equal(created.status, 201);
  const project = await created.json();
  assert.deepEqual(
    project.plates.map(({ number }) => number),
    [1, 3],
  );
  const response = await f.request(`/api/v1/projects/${project.id}/file`);
  const downloaded = Buffer.from(await response.arrayBuffer());
  assert.equal(downloaded.length, project.size);
  const updated = await readArchive(downloaded);
  assert.deepEqual([...updated.keys()].sort(), [...original.keys()].sort());
  for (const number of [1, 3]) {
    const name = `Metadata/plate_${number}.gcode`;
    const expected = original.get(name).toString().replaceAll('  G130', '  ;G130');
    assert.equal(updated.get(name).toString(), expected);
    assert.equal(
      updated.get(`${name}.md5`).toString().toLowerCase(),
      createHash('md5').update(expected).digest('hex'),
    );
  }
  const settings = JSON.parse(updated.get('Metadata/project_settings.config'));
  assert.match(settings.machine_start_gcode, /\n  ;G130 /);
  assert.equal(settings.brim_width, '5');
  assert.deepEqual(updated.get('3D/3dmodel.model'), original.get('3D/3dmodel.model'));
});
