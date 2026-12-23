import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';

async function ui() {
  const nodes = new Map();
  const node = (selector) => {
    if (!nodes.has(selector))
      nodes.set(selector, {
        textContent: '',
        innerHTML: '',
        hidden: false,
        disabled: false,
        classList: { toggle() {} },
        addEventListener() {},
      });
    return nodes.get(selector);
  };
  const source = await readFile(new URL('../public/app.js', import.meta.url), 'utf8');
  const context = vm.createContext({
    document: { querySelector: node, querySelectorAll: () => [] },
    setTimeout,
    clearTimeout,
  });
  vm.runInContext(source.slice(0, source.indexOf("$('#today')")), context);
  vm.runInContext(
    `UI.printer = { fresh: true, connection: 'connected', status: 'IDLE', sdcard: false, printError: 0 }; api = async url => url.includes('queue') ? { active: false, status: 'idle', items: [] } : [{ id: 'a', name: '01-Part-AMS1', size: 10, addedAt: '2026-11-08', plates: [{number: 1}] }];`,
    context,
  );
  return { nodes, node, context };
}

test('print files show the upload time in Vietnam local time', async () => {
  const f = await ui();
  vm.runInContext(
    `UI.projects = [{ id: 'a', name: '01-Part-AMS1', size: 10, addedAt: '2026-11-29T03:15:00.000Z', plates: [{number: 1}], folderId: '' }]; UI.folders = []; UI.folderId = ''; renderLibrary();`,
    f.context,
  );
  const html = f.node('#projects-list').innerHTML;
  assert.match(html, /Tải lên/);
  assert.match(html, /29\/11\/2026/);
  assert.match(html, /10:15/);
});

test('missing SD card does not lock the print setup button without explanation', async () => {
  const f = await ui();
  await vm.runInContext('loadProjects()', f.context);
  const html = f.node('#projects-list').innerHTML;
  assert.doesNotMatch(
    html,
    /class="[^"]*project-print[^>]*\sdisabled(?:\s|>)/,
    'print setup must remain clickable so the user can inspect the blocking reason',
  );
});

test('a reported printer error does not disable the print button', async () => {
  const f = await ui();
  f.node('#print-dialog').open = true;
  vm.runInContext(
    `UI.projects = []; UI.printer = { fresh: true, status: 'IDLE', sdcard: true, printError: 50348044, jobPending: false, configPending: false, maintenance: { active: false } }; UI.queue = { active: false, status: 'idle', items: [], completed: 0 }; renderPrintControls();`,
    f.context,
  );
  assert.equal(f.node('#print-form button[type=submit]').disabled, false);
  assert.equal(f.node('#print-error').textContent, '');
  assert.doesNotMatch(f.node('#print-readiness').textContent, /báo lỗi/);
});

test('the file picker uploads every selected sliced file and keeps going after one rejection', async () => {
  const f = await ui();
  const sent = [];
  f.context.File = File;
  f.context.FormData = FormData;
  vm.runInContext(
    `api = async (_url, options) => { const file = options.body.get('file'); sent.push(file.name); if (file.name.startsWith('bad')) throw new Error('tệp hỏng'); return {}; }; loadProjects = async () => { reloaded = true }; toast = (message) => { notices.push(message) }; sent = []; notices = []; reloaded = false;`,
    f.context,
  );
  f.context.sent = sent;
  f.node('#file-input').files = [
    new File(['a'], '01.gcode.3mf'),
    new File(['b'], 'note.txt'),
    new File(['c'], 'bad.gcode.3mf'),
    new File(['d'], '02.gcode.3mf'),
  ];
  await assert.rejects(vm.runInContext('uploadFile()', f.context), /note\.txt/);
  assert.deepEqual([...f.context.sent], ['01.gcode.3mf', 'bad.gcode.3mf', '02.gcode.3mf']);
  assert.deepEqual([...f.context.notices], ['Đã thêm 2 tệp vào thư viện.']);
  assert.equal(f.context.reloaded, true);
  const html = await readFile(new URL('../server/views/index.html', import.meta.url), 'utf8');
  assert.match(html, /id="file-input"[^>]*\bmultiple\b/);
});

test('library navigation filters files and offers a destination for upload and moving files', async () => {
  const f = await ui();
  vm.runInContext(
    `
    UI.folderId = 'folder-a';
    api = async url => url === '/projects/folders' ? [
      {id: 'folder-a', name: 'Batman <parts>'}, {id: 'folder-b', name: 'Other'}
    ] : [
      {id: 'old', name: 'Legacy', plates: [], size: 12, addedAt: '2026-11-08'},
      {id: 'inside', name: 'Head', folderId: 'folder-a', plates: [], size: 10, addedAt: '2026-11-08'},
      {id: 'outside', name: 'Base', folderId: 'folder-b', plates: [], size: 10, addedAt: '2026-11-08'}
    ];
  `,
    f.context,
  );
  await vm.runInContext('loadProjects()', f.context);
  assert.match(f.node('#projects-list').innerHTML, /Head/);
  assert.doesNotMatch(f.node('#projects-list').innerHTML, /Legacy|Base/);
  assert.equal(f.node('#upload-folder').value, 'folder-a');
  assert.match(f.node('#upload-folder').innerHTML, /Batman &lt;parts&gt;/);
  assert.match(f.node('#projects-list').innerHTML, /data-move-project="inside"/);
  assert.match(f.node('#library-folders').innerHTML, /data-drop-folder="folder-b"/);
  vm.runInContext("openLibraryFolder('')", f.context);
  assert.match(f.node('#projects-list').innerHTML, /Legacy/);
  assert.doesNotMatch(f.node('#projects-list').innerHTML, />Head<|>Base</);
  assert.equal(f.node('#upload-folder').value, '');
});

test('file picker sends the selected folder with every upload', async () => {
  const f = await ui();
  f.context.FormData = FormData;
  f.context.sent = [];
  f.node('#upload-folder').value = 'folder-b';
  f.node('#file-input').files = [new File(['a'], '01.gcode.3mf'), new File(['b'], '02.gcode.3mf')];
  vm.runInContext(
    `
    UI.folderId = 'folder-a';
    api = async (_url, options) => { sent.push([options.body.get('file').name, options.body.get('folderId')]); return {}; };
    loadProjects = async () => {}; toast = () => {};
  `,
    f.context,
  );
  await vm.runInContext('uploadFile()', f.context);
  assert.deepEqual(
    f.context.sent.map((item) => Array.from(item)),
    [
      ['01.gcode.3mf', 'folder-b'],
      ['02.gcode.3mf', 'folder-b'],
    ],
  );
});

test('dropping local files uploads into the drop target and dropping an existing file moves it', async () => {
  const f = await ui();
  f.context.FormData = FormData;
  f.context.sent = [];
  vm.runInContext(
    `
    UI.projects = [{ id: 'inside', folderId: 'folder-a', name: 'Head' }];
    api = async (url, options) => {
      sent.push({url, method: options.method, folderId: options.body instanceof FormData ? options.body.get('folderId') : options.body.folderId});
      return {};
    };
    loadProjects = async () => {}; toast = () => {};
  `,
    f.context,
  );
  let prevented = 0;
  const target = { dataset: { dropFolder: 'folder-b' }, classList: { remove() {} } };
  f.context.dropEvent = {
    preventDefault() {
      prevented++;
    },
    target: { closest: () => target },
    dataTransfer: { files: [new File(['a'], '01.gcode.3mf')], getData: () => '' },
  };
  await vm.runInContext('handleLibraryDrop(dropEvent)', f.context);
  f.context.dropEvent.dataTransfer = { files: [], getData: () => 'inside' };
  await vm.runInContext('handleLibraryDrop(dropEvent)', f.context);
  assert.equal(prevented, 2);
  assert.deepEqual(JSON.parse(JSON.stringify(f.context.sent)), [
    { url: '/projects', method: 'POST', folderId: 'folder-b' },
    { url: '/projects/inside/folder', method: 'PATCH', folderId: 'folder-b' },
  ]);
});

test('file library has one action to start every file and a visible readiness explanation', async () => {
  const html = await readFile(new URL('../server/views/index.html', import.meta.url), 'utf8');
  assert.match(html, /id="print-all-button"/);
  assert.match(html, /id="print-readiness"/);
  assert.match(html, /id="queue-status"/);
});

test('single prints and the queue offer a printer timelapse that is on by default', async () => {
  const html = await readFile(new URL('../server/views/index.html', import.meta.url), 'utf8');
  for (const id of ['print-timelapse', 'queue-timelapse'])
    assert.match(html, new RegExp(`<input type="checkbox" id="${id}" checked`));
  const source = await readFile(new URL('../public/app.js', import.meta.url), 'utf8');
  assert.match(source, /timelapse: \$\('#print-timelapse'\)\.checked/);

  const f = await ui();
  f.context.sent = [];
  vm.runInContext(
    `api = async (url, options) => { sent.push(JSON.stringify([url, options.body])); return { active: true, status: 'preparing', items: [], completed: 0 }; };
    toast = () => {}; loadState = async () => {}; renderPrintControls = () => {};`,
    f.context,
  );
  for (const checked of [true, false]) {
    f.node('#queue-timelapse').checked = checked;
    vm.runInContext('UI.queue = { active: false }', f.context);
    await vm.runInContext('startPrintQueue()', f.context);
  }
  assert.deepEqual(
    f.context.sent.map((item) => JSON.parse(item)),
    [true, false].map((timelapse) => ['/projects/queue/start', { confirmed: true, timelapse }]),
  );
});

test('each print file card offers a download link to the project file endpoint', async () => {
  const f = await ui();
  await vm.runInContext('loadProjects()', f.context);
  const html = f.node('#projects-list').innerHTML;
  assert.match(html, /href="\/api\/v1\/projects\/a\/file"/);
  assert.match(html, />Tải xuống</);
});

async function grayPrintSetup({
  name = '04-Than-chan-XAM-AMS4',
  colors = ['#FFFFFF', '#000000', '#E8C4B0', '#808080'],
  emptyFourth = false,
  mode = 'auto',
} = {}) {
  const f = await ui();
  f.node('#print-source').value = 'ams';
  f.node('#print-plate').value = '1';
  f.node('#print-mapping-mode').value = mode;
  const trays = colors.map((color, id) => ({
    id: String(id),
    type: emptyFourth && id === 3 ? '' : 'PLA',
    color,
  }));
  vm.runInContext(
    `UI.selectedProject = ${JSON.stringify({ name, plates: [{ number: 1, filamentCount: 4, filaments: [{ id: 4, type: 'PLA', color: '#808080' }] }] })}; UI.printer.ams = ${JSON.stringify([{ id: '0', trays }])}; renderMapping();`,
    f.context,
  );
  return f.node('#print-mapping').innerHTML;
}

test('individual print automatically maps gray filament 4 to the gray fourth AMS tray and shows its color', async () => {
  const html = await grayPrintSetup();
  assert.match(html, /<option\b[^>]*value="3"[^>]*\bselected\b/);
  assert.doesNotMatch(html, /<option\b[^>]*value="[012]"[^>]*\bselected\b/);
  assert.match(html, /Xám/);
  assert.match(html, /#808080/);
  assert.match(html, /A4/);
});

test('individual print finds the unique color match even without an AMS suffix', async () => {
  const html = await grayPrintSetup({ name: 'gray-part' });
  assert.match(html, /<option\b[^>]*value="3"[^>]*\bselected\b/);
});

test('individual print never substitutes black when the required gray tray is unconfigured', async () => {
  const html = await grayPrintSetup({ emptyFourth: true });
  assert.doesNotMatch(html, /<option\b[^>]*value="\d+"[^>]*\bselected\b/);
  assert.match(html, /A4[^<]*chưa khai báo/i);
  assert.match(html, /<option\b[^>]*value="1"[^>]*\bdisabled\b/);
});

test('individual print leaves ambiguous gray trays for explicit selection', async () => {
  const html = await grayPrintSetup({
    name: 'gray-part',
    colors: ['#808080', '#000000', '#E8C4B0', '#808080'],
  });
  assert.doesNotMatch(html, /<option\b[^>]*value="\d+"[^>]*\bselected\b/);
  assert.match(html, /nhiều khay/i);
});

test('individual print does not silently replace an explicitly named fourth tray with another gray tray', async () => {
  const html = await grayPrintSetup({ colors: ['#808080', '#000000', '#E8C4B0', '#FFFFFF'] });
  assert.doesNotMatch(html, /<option\b[^>]*value="\d+"[^>]*\bselected\b/);
  assert.match(html, /A4[^<]*không khớp/);
});

test('individual print matches RGB colors case insensitively and ignores the alpha channel', async () => {
  const html = await grayPrintSetup({
    colors: ['#ffffffFF', '#000000FF', '#e8c4b0FF', '#808080FF'],
  });
  assert.match(html, /<option\b[^>]*value="3"[^>]*\bselected\b/);
});

test('manual individual print exposes A1-A4 without preselecting or locking trays to the filename or color', async () => {
  const html = await grayPrintSetup({ mode: 'manual' });
  assert.match(html, /Chọn khay in/);
  assert.match(html, /<input\b[^>]*type="hidden"[^>]*data-filament="4"[^>]*value=""/);
  for (const value of [0, 1, 2, 3]) {
    const button = html.match(new RegExp(`<button\\b[^>]*data-print-tray="${value}"[^>]*>`))?.[0];
    assert.ok(button, `A${value + 1} must be a directly clickable button`);
    assert.doesNotMatch(button, /\bdisabled\b/);
    assert.match(button, /type="button"/);
    assert.match(button, /aria-pressed="false"/);
  }
});

test('manual individual print allows an unconfigured tray while clearly showing its unknown material', async () => {
  const html = await grayPrintSetup({ mode: 'manual', emptyFourth: true });
  const button = html.match(/<button\b[^>]*data-print-tray="3"[^>]*>[\s\S]*?<\/button>/)?.[0];
  assert.ok(button);
  assert.doesNotMatch(button, /\bdisabled\b/);
  assert.match(button, /Chưa khai báo/);
});

test('manual print can select a PLA tray for a PETG plate and reports both materials', async () => {
  const f = await ui();
  f.node('#print-source').value = 'ams';
  f.node('#print-plate').value = '5';
  f.node('#print-mapping-mode').value = 'manual';
  vm.runInContext(
    `UI.selectedProject = { name: 'Test-project-PLA', plates: [{ number: 5, filamentCount: 5, filaments: [{ id: 5, type: 'PETG', color: '#00FFFF', grams: 24.6 }] }] }; UI.printer.ams = [{ id: '0', trays: ['#000000', '#C1C1C1', '#000000', '#C1C1C1'].map((color, id) => ({ id: String(id), type: 'PLA', color })) }]; renderMapping();`,
    f.context,
  );
  const mapping = f.node('#print-mapping');
  const buttons = [...mapping.innerHTML.matchAll(/<button\b[^>]*data-print-tray="\d+"[^>]*>/g)];
  assert.equal(buttons.length, 4);
  for (const [button] of buttons) assert.doesNotMatch(button, /\bdisabled\b/);
  vm.runInContext(
    `choosePrintTray({ target: { closest: () => ({ dataset: { trayFilament: '5', printTray: '1' } }) } });`,
    f.context,
  );
  const selection = vm.runInContext('readPrintMapping(UI.selectedProject.plates[0])', f.context);
  assert.deepEqual(Array.from(selection), [-1, -1, -1, -1, 1]);
  assert.match(f.node('#print-mapping-summary').textContent, /A2.*PLA.*slice.*PETG/i);

  f.node('#print-mapping-mode').value = 'auto';
  vm.runInContext('renderMapping();', f.context);
  assert.match(mapping.innerHTML, /<option\b[^>]*value="1"[^>]*\bdisabled\b/);
});

test('manual print reads A2 for filament 4 and explains the selected spool color', async () => {
  const f = await ui();
  f.node('#print-source').value = 'ams';
  f.node('#print-plate').value = '1';
  f.node('#print-mapping-mode').value = 'manual';
  f.node('[data-filament="4"]').value = '1';
  vm.runInContext(
    `UI.selectedProject = { name: 'gray-AMS4', plates: [{ number: 1, filamentCount: 4, filaments: [{ id: 4, type: 'PLA', color: '#808080' }] }] }; UI.printer.ams = [{ id: '0', trays: [{ id: '1', type: 'PLA', color: '#000000' }] }]; updateMappingSummary();`,
    f.context,
  );
  const mapping = vm.runInContext('readPrintMapping(UI.selectedProject.plates[0])', f.context);
  assert.deepEqual(Array.from(mapping), [-1, -1, -1, 1]);
  assert.match(f.node('#print-mapping-summary').textContent, /A2/);
  assert.match(f.node('#print-mapping-summary').textContent, /khác màu/i);
});

test('an unselected tray cannot silently become A1 when building an individual print', async () => {
  const f = await ui();
  f.node('#print-source').value = 'ams';
  f.node('[data-filament="4"]').value = '';
  assert.throws(
    () =>
      vm.runInContext('readPrintMapping({ filamentCount: 4, filaments: [{ id: 4 }] })', f.context),
    /Chọn khay/,
  );
});

test('manual print preserves the project filament positions when selecting more than one tray', async () => {
  const f = await ui();
  f.node('#print-source').value = 'ams';
  f.node('[data-filament="1"]').value = '1';
  f.node('[data-filament="4"]').value = '3';
  const mapping = vm.runInContext(
    'readPrintMapping({ filamentCount: 4, filaments: [{ id: 1 }, { id: 4 }] })',
    f.context,
  );
  assert.deepEqual(Array.from(mapping), [1, -1, -1, 3]);
});

test('print setup displays the printer-reported backup for the selected starting tray', async () => {
  const f = await ui();
  f.node('#print-source').value = 'ams';
  f.node('#print-plate').value = '1';
  f.node('[data-filament="1"]').value = '0';
  vm.runInContext(
    `UI.selectedProject = { plates: [{ number: 1, filaments: [{ id: 1, type: 'PLA' }] }] };
    UI.printer.ams = [{ id: '0', trays: [{ id: '0', type: 'PLA' }, { id: '3', type: 'PLA' }] }];
    UI.printer.amsAutoRefill = true; UI.printer.amsRefillGroups = [[{ amsId: 0, trayId: 0 }, { amsId: 0, trayId: 3 }]]; updateMappingSummary();`,
    f.context,
  );
  const summary = f.node('#print-refill-summary');
  assert.match(summary.textContent, /A1.*A4/);
  vm.runInContext('UI.printer.amsAutoRefill = false; updateMappingSummary();', f.context);
  assert.match(summary.textContent, /đang tắt/);
  assert.doesNotMatch(summary.textContent, /A4/);
  f.node('#print-source').value = 'external';
  vm.runInContext('updateMappingSummary();', f.context);
  assert.equal(summary.hidden, true);
});

test('print setup swaps the preview to the image of the selected plate', async () => {
  const f = await ui();
  f.node('#print-dialog').showModal = () => {};
  f.node('#print-form').reset = () => {};
  vm.runInContext(
    `UI.projects = [{ id: 'abc', name: 'Goku-SSJ4-10cm-P2S', size: 10, addedAt: '2026-11-08', plates: [{ number: 1, seconds: 8700, filamentCount: 1, filaments: [{id:1,type:'PLA'}] }, { number: 5, seconds: 780, filamentCount: 2, filaments: [{id:1,type:'PETG'},{id:2,type:'TPU'}] }] }]; UI.printer.ams = [{ id: '0', trays: [] }]; openPrint('abc');`,
    f.context,
  );
  const options = f.node('#print-plate').innerHTML;
  assert.match(options, /Plate 1 · PLA/);
  assert.match(options, /Plate 5 · PETG \+ TPU/);
  const preview = f.node('#print-preview');
  assert.equal(preview.src, '/api/v1/projects/abc/preview?plate=1');
  assert.match(preview.alt, /Plate 1/);
  const staleLoad = preview.onload;
  f.node('#print-plate').value = '5';
  vm.runInContext('selectPrintPlate()', f.context);
  assert.equal(preview.src, '/api/v1/projects/abc/preview?plate=5');
  assert.match(preview.alt, /Plate 5/);
  assert.equal(preview.hidden, true);
  staleLoad();
  assert.equal(preview.hidden, true);
  preview.onload();
  assert.equal(preview.hidden, false);
});

test('the printing screen shows the plate image of the file currently printing', async () => {
  const f = await ui();
  const id = 'a'.repeat(32);
  vm.runInContext(
    `UI.projects = [
      { id: '${id}', name: '01-Batman-AMS1', plates: [{ number: 1, filaments: [{type:'PLA'}] }, { number: 5, filaments: [{type:'PETG'}, {type:'PETG'}] }] },
      { id: 'other', name: '02-Base-AMS2', plates: [{ number: 1 }] }
    ];
    UI.printer = { fresh: true, status: 'RUNNING', task: '01-Batman-AMS1', activeFile: '/data/Metadata/plate_5.gcode', activeFilament: {source:'ams', amsId:0, trayId:0, type:'PLA'}, ams: [{id:'0'}] };
    UI.queue = { active: true, status: 'printing', items: [], completed: 0 };
    renderJobPreview();`,
    f.context,
  );
  const preview = f.node('#job-preview');
  assert.equal(preview.src, `/api/v1/projects/${id}/preview?plate=5`);
  assert.match(preview.alt, /Plate 5/);
  assert.equal(preview.hidden, true);
  assert.equal(f.node('#printer-illustration').hidden, false);
  preview.onload();
  assert.equal(preview.hidden, false);
  assert.equal(f.node('#job-preview-frame').hidden, false);
  assert.equal(f.node('#printer-illustration').hidden, true);
  assert.equal(f.node('#printer-platform').hidden, true);
  assert.match(f.node('#job-preview-caption').textContent, /01-Batman-AMS1 · Plate 5/);
  assert.match(f.node('#job-description').textContent, /Plate 5/);
  assert.match(f.node('#job-material').textContent, /Trong tệp.*PETG.*Đang nạp.*A1.*PLA/);
  const staleLoad = preview.onload;
  vm.runInContext(
    `UI.printer.activeFile = '/data/Metadata/plate_1.gcode'; renderJobPreview();`,
    f.context,
  );
  assert.equal(preview.src, `/api/v1/projects/${id}/preview?plate=1`);
  assert.equal(preview.hidden, true);
  staleLoad();
  assert.equal(preview.hidden, true);
  assert.equal(f.node('#printer-illustration').hidden, false);
  preview.onload();
  assert.equal(preview.hidden, false);
  assert.equal(f.node('#printer-illustration').hidden, true);
  vm.runInContext(`UI.printer.status = 'IDLE'; renderJobPreview();`, f.context);
  assert.equal(f.node('#job-preview-frame').hidden, true);
  assert.equal(f.node('#job-material').hidden, true);
  assert.equal(f.node('#printer-illustration').hidden, false);
  assert.equal(preview.hidden, true);
});

test('the file reported by the printer selects that project even when names collide', async () => {
  const f = await ui();
  const id = 'b'.repeat(32);
  vm.runInContext(
    `UI.projects = [
      { id: 'one', name: 'Same', plates: [{ number: 1 }] },
      { id: '${id}', name: 'Same', plates: [{ number: 2 }, { number: 8 }] }
    ];
    UI.printer = { status: 'PAUSE', task: 'Same', activeFile: '/cache/${id}.gcode.3mf' };
    UI.queue = { active: true, status: 'printing', items: [{ id: '${id}', name: 'Same', plate: 8, status: 'printing' }] };
    renderJobPreview();`,
    f.context,
  );
  assert.equal(f.node('#job-preview').src, `/api/v1/projects/${id}/preview?plate=8`);
});

test('a duplicated file name does not show the wrong plate image', async () => {
  const f = await ui();
  vm.runInContext(
    `UI.projects = [
      { id: 'one', name: 'Same', plates: [{ number: 1 }] },
      { id: 'two', name: 'Same', plates: [{ number: 1 }] }
    ];
    UI.printer = { status: 'RUNNING', task: 'Same', activeFile: '/data/Metadata/plate_1.gcode' };
    UI.queue = { active: false, status: 'idle', items: [] };
    renderJobPreview();`,
    f.context,
  );
  assert.equal(f.node('#job-preview').hidden, true);
  assert.equal(f.node('#printer-illustration').hidden, false);
  assert.equal(f.node('#job-preview-frame').hidden, true);
});

test('the queue card previews the plate the queue is printing', async () => {
  const f = await ui();
  vm.runInContext(
    `UI.projects = [{ id: 'abc', name: '03-Cape <red>', plates: [{ number: 2 }, { number: 4, filaments: [{type:'PETG'}] }] }];
    UI.printer = { status: 'IDLE' };
    UI.queue = { active: true, status: 'printing', completed: 0, items: [
      { id: 'abc', name: '03-Cape <red>', plate: 4, status: 'printing' }
    ] };
    renderPrintControls();`,
    f.context,
  );
  const preview = f.node('#queue-preview');
  assert.equal(preview.src, '/api/v1/projects/abc/preview?plate=4');
  assert.equal(preview.hidden, true);
  assert.equal(f.node('#queue-preview-frame').hidden, true);
  preview.onload();
  assert.equal(preview.hidden, false);
  assert.equal(f.node('#queue-preview-frame').hidden, false);
  assert.equal(
    f.node('#queue-preview-caption').textContent,
    'Đang in 03-Cape <red> · Plate 4 · PETG',
  );
  assert.match(f.node('#queue-items').innerHTML, /Plate 4 · PETG/);
  preview.onerror();
  assert.equal(f.node('#queue-preview-frame').hidden, true);
});

test('manual selection summary identifies an unconfigured A4 and asks to check the sliced material', async () => {
  const f = await ui();
  f.node('#print-source').value = 'ams';
  f.node('#print-plate').value = '1';
  f.node('#print-mapping-mode').value = 'manual';
  f.node('[data-filament="4"]').value = '3';
  vm.runInContext(
    `UI.selectedProject = { name: 'gray-AMS4', plates: [{ number: 1, filamentCount: 4, filaments: [{ id: 4, type: 'PLA', color: '#808080' }] }] }; UI.printer.ams = [{ id: '0', trays: [{ id: '3', type: '', color: '#70777d' }] }]; updateMappingSummary();`,
    f.context,
  );
  const text = f.node('#print-mapping-summary').textContent;
  assert.match(text, /A4/);
  assert.match(text, /chưa khai báo/i);
  assert.match(text, /PLA/);
});

test('a file shows one cover and a separate button for the interactive preview', async () => {
  const f = await ui();
  await vm.runInContext('loadProjects()', f.context);
  const cards = f.node('#projects-list').innerHTML;
  const art = cards.match(/<div class="project-art">([\s\S]*?)<\/div>/)?.[1] ?? '';
  assert.match(art, /<img src="\/api\/v1\/projects\/a\/preview"[^>]*loading="lazy"/);
  assert.equal((art.match(/<img\b/g) ?? []).length, 1);
  assert.match(art, /<button[^>]*data-view-project="a"[^>]*>Xem 3D<\/button>/);
  assert.doesNotMatch(art, /<canvas\b/);
  const html = await readFile(new URL('../server/views/index.html', import.meta.url), 'utf8');
  assert.match(html, /id="model-front"/);
  assert.match(html, /id="model-rear"/);
  assert.match(html, /id="model-closeup"/);
  assert.match(html, /id="model-angle"[^>]+type="range"/);
  assert.doesNotMatch(html, /id="model-image"/);
});

test('a saved view opens the requested plate and angle after resolving the library file', async () => {
  const f = await ui();
  f.context.URLSearchParams = URLSearchParams;
  vm.runInContext(
    `
    calls = [];
    UI.projects = [{ id: 'a', name: 'Part', folderId: 'folder-a', plates: [{ number: 1 }, { number: 2 }] }];
    openModelPreview = (id, options) => calls.push([id, options]);
    switchPage = (page) => { UI.page = page };
    openLibraryFolder = (id) => { UI.folderId = id };
    openLinkedModelPreview('?project=missing&plate=2&view=rear');
    openLinkedModelPreview('?project=a&plate=2&view=rear&closeup=1');
    `,
    f.context,
  );
  assert.deepEqual(JSON.parse(JSON.stringify(f.context.calls)), [
    ['a', { plate: '2', view: 'rear', closeup: true }],
  ]);
  assert.equal(vm.runInContext('UI.page', f.context), 'files');
  assert.equal(vm.runInContext('UI.folderId', f.context), 'folder-a');
});

test('opening a preview applies the saved front angle, tilt and lettering contrast for that file', async () => {
  const f = await ui();
  f.context.Option = class {};
  f.node('#model-plate').replaceChildren = () => {};
  f.node('#model-dialog').showModal = () => {};
  const options = vm.runInContext(
    `UI.projects = [
      {
        id: 'a',
        name: 'Hensley',
        plates: [{ number: 1 }],
        previewView: { frontAngle: 135, tilt: 21, bodyShade: 0.82 },
      },
      { id: 'b', name: 'Figure', plates: [{ number: 1 }] },
    ];
    loadModelPreview = async () => {};
    openModelPreview('a', { view: 'rear' });
    const hensley = modelOptions;
    openModelPreview('b');
    JSON.stringify([hensley, modelOptions]);`,
    f.context,
  );
  assert.deepEqual(JSON.parse(options), [
    { frontAngle: 135, tilt: 21, bodyShade: 0.82, view: 'rear' },
    {},
  ]);
});
