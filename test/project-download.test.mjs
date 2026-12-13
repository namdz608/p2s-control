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

async function slicedFile(priming = false, models = {}) {
  const zip = new yazl.ZipFile();
  for (const [name, xml] of Object.entries(models)) {
    if (name !== 'Metadata/slice_info.config') zip.addBuffer(Buffer.from(xml), name);
  }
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
    if (!models['3D/3dmodel.model'])
      zip.addBuffer(Buffer.from([0, 255, 10, 128]), '3D/3dmodel.model');
  }
  zip.addBuffer(
    Buffer.from(
      models['Metadata/slice_info.config'] ??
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
  const model = await f.request(`/api/v1/projects/${project.id}/model?plate=1`);
  assert.equal(model.status, 404);
  assert.deepEqual(await model.json(), { error: 'Tệp không có mô hình 3D cho plate này.' });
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

test('3D preview loads only the selected plate and preserves component and instance transforms', async (t) => {
  const f = await fixture(t);
  const contents = await slicedFile(true, {
    'Metadata/model_settings.config': `<config>
      <plate><metadata key="plater_id" value="1"/><model_instance>
        <metadata key="object_id" value="2"/><metadata key="instance_id" value="0"/>
      </model_instance></plate>
      <plate><metadata key="plater_id" value="3"/><model_instance>
        <metadata key="object_id" value="2"/><metadata key="instance_id" value="1"/>
      </model_instance></plate>
    </config>`,
    '3D/3dmodel.model': `<model xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06">
      <resources><object id="2"><components><component p:path="/3D/Objects/part.model"
        objectid="1" transform="1 0 0 0 1 0 0 0 1 0 5 0"/></components></object></resources>
      <build><item objectid="2"/><item objectid="2" transform="0 1 0 -1 0 0 0 0 1 320 40 3"/></build>
    </model>`,
    '3D/Objects/part.model': `<model><resources><object id="1"><mesh><vertices>
      <vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/>
    </vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources></model>`,
  });
  const form = new FormData();
  form.append('file', new Blob([contents]), 'model.gcode.3mf');
  const created = await fetch(`${f.origin}/api/v1/projects`, {
    method: 'POST',
    headers: { origin: f.origin, cookie: f.cookie },
    body: form,
  });
  assert.equal(created.status, 201);
  const project = await created.json();
  const url = `/api/v1/projects/${project.id}/model`;
  const response = await f.request(`${url}?plate=3`);
  assert.equal(response.status, 200);
  assert.deepEqual(await response.json(), {
    meshes: [{ positions: [0, 0, 0, 1, 0, 0, 0, 1, 0], indices: [0, 1, 2] }],
    instances: [{ mesh: 0, matrix: [0, 1, 0, -1, 0, 0, 0, 0, 1, 315, 40, 3], color: '#FFFFFF' }],
  });
  const first = await (await f.request(`${url}?plate=1`)).json();
  assert.deepEqual(first.instances[0].matrix, [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 5, 0]);
  assert.equal((await f.request(`${url}?plate=2`)).status, 404);
  await f.request('/api/v1/auth/logout', 'POST', {});
  assert.equal((await f.request(`${url}?plate=3`)).status, 401);
});

test('3D preview returns a reduced mesh for a plate with more than 32 MiB of model XML', async (t) => {
  const f = await fixture(t);
  const side = 260;
  const vertices = [];
  const triangles = [];
  const padding = ' '.repeat(500);
  for (let y = 0; y < side; y++) {
    for (let x = 0; x < side; x++) {
      vertices.push(`<vertex x="${x}" y="${y}" z="0"${padding}/>`);
      if (x === side - 1 || y === side - 1) continue;
      const i = y * side + x;
      triangles.push(`<triangle v1="${i}" v2="${i + 1}" v3="${i + side}"/>`);
      triangles.push(`<triangle v1="${i + 1}" v2="${i + side + 1}" v3="${i + side}"/>`);
    }
  }
  const model = `<model><resources><object id="1"><mesh><vertices>${vertices.join('')}</vertices>
    <triangles>${triangles.join('')}</triangles></mesh></object></resources><build><item objectid="1"/></build></model>`;
  assert.ok(Buffer.byteLength(model) > 32 * 1024 ** 2);
  const form = new FormData();
  form.append(
    'file',
    new Blob([await slicedFile(false, { '3D/3dmodel.model': model })]),
    'dense.gcode.3mf',
  );
  const created = await fetch(`${f.origin}/api/v1/projects`, {
    method: 'POST',
    headers: { origin: f.origin, cookie: f.cookie },
    body: form,
  });
  assert.equal(created.status, 201);
  const project = await created.json();
  const response = await f.request(`/api/v1/projects/${project.id}/model?plate=1`);
  assert.equal(response.status, 200);
  const { meshes, instances } = await response.json();
  assert.equal(instances.length, 1);
  const { positions, indices } = meshes[0];
  assert.ok(indices.length > 0 && indices.length < triangles.length * 3);
  assert.ok(indices.every((index) => index >= 0 && index < positions.length / 3));
  const x = positions.filter((_, index) => index % 3 === 0);
  const y = positions.filter((_, index) => index % 3 === 1);
  assert.deepEqual(
    [Math.min(...x), Math.max(...x), Math.min(...y), Math.max(...y)],
    [0, side - 1, 0, side - 1],
  );
});

test('3D preview hides slicer guides and preserves object, part and painted filament colors', async (t) => {
  const f = await fixture(t);
  const mesh = (triangles) => `<mesh><vertices><vertex x="0" y="0" z="0"/>
    <vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/><vertex x="1" y="1" z="0"/>
    </vertices><triangles>${triangles}</triangles></mesh>`;
  const contents = await slicedFile(false, {
    '3D/3dmodel.model': `<model><resources>
      <object id="1"><components><component objectid="2"/><component objectid="3"/><component objectid="4"/><component objectid="5"/><component objectid="6"/><component objectid="7"/><component objectid="8"/></components></object>
      <object id="2">${mesh('<triangle v1="0" v2="1" v3="2"/><triangle v1="1" v2="3" v3="2" paint_color="8"/>')}</object>
      <object id="3">${mesh('<triangle v1="0" v2="1" v3="2"/>')}</object>
      ${[4, 5, 6, 7, 8].map((id) => `<object id="${id}">${mesh('<triangle v1="0" v2="1" v3="2"/>')}</object>`).join('')}
    </resources><build><item objectid="1"/></build></model>`,
    'Metadata/model_settings.config': `<config><object id="1"><metadata key="extruder" value="1"/>
      <part id="3" subtype="normal_part"><metadata key="extruder" value="3"/></part>
      <part id="4" subtype="support_enforcer"/>
      <part id="5" subtype="support_blocker"/>
      <part id="6" subtype="negative_part"/>
      <part id="7" subtype="modifier"/>
      <part id="8" subtype="modifier_part"><metadata key="wall_loops" value="4"/></part>
    </object></config>`,
    'Metadata/slice_info.config': `<config><plate><metadata key="index" value="1"/>
      <filament id="1" color="#000000"/><filament id="2" color="#FF0000"/>
      <filament id="3" color="#FFFFFF"/></plate></config>`,
  });
  const form = new FormData();
  form.append('file', new Blob([contents]), 'colored.gcode.3mf');
  const created = await fetch(`${f.origin}/api/v1/projects`, {
    method: 'POST',
    headers: { origin: f.origin, cookie: f.cookie },
    body: form,
  });
  assert.equal(created.status, 201);
  const project = await created.json();
  const url = `/api/v1/projects/${project.id}/model?plate=1`;
  const response = await f.request(url);
  assert.equal(response.status, 200);
  const original = await response.json();
  assert.equal(original.meshes.length, 3);
  assert.deepEqual(
    original.instances.map(({ color }) => color),
    ['#000000', '#FF0000', '#FFFFFF'],
  );

  assert.equal(response.headers.get('content-encoding'), 'gzip');
  await rm(f.projects.model.file(project.id, 'gcode.3mf'));
  const warm = await f.request(url, 'GET', undefined, { 'accept-encoding': 'identity' });
  assert.equal(warm.status, 200);
  assert.equal(warm.headers.get('content-encoding'), null);
  assert.deepEqual(await warm.json(), original);
  assert.equal((await f.request(`/api/v1/projects/${project.id}`, 'DELETE')).status, 200);
  assert.equal((await f.request(url)).status, 404);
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
