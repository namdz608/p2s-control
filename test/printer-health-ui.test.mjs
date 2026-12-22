import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';

async function fixture() {
  const nodes = new Map();
  const node = (selector) => {
    if (!nodes.has(selector))
      nodes.set(selector, {
        textContent: '',
        innerHTML: '',
        hidden: false,
        disabled: false,
        dataset: {},
        listeners: {},
        attributes: {},
        checked: true,
        classList: { toggle() {} },
        addEventListener(type, listener) {
          this.listeners[type] = listener;
        },
        setAttribute(name, value) {
          this.attributes[name] = value;
        },
        removeAttribute() {},
        showModal() {
          this.open = true;
        },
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
    `UI.settings = { configured: true }; UI.printer = {fresh:true,status:'IDLE',printError:0,maintenance:{active:false}};`,
    context,
  );
  return { node, context, source };
}

test('AMS refill switch waits for the printer and uses the confirmed setting', async () => {
  const f = await fixture();
  vm.runInContext(
    `calls = []; UI.printer.ams = [{ id: '0' }]; UI.printer.amsAutoRefill = false;
    UI.printer.amsRefillGroups = [[{ amsId: 0, trayId: 0 }, { amsId: 0, trayId: 2 }]];
    api = (url, options) => new Promise(resolve => { calls.push({ url, body: options.body }); respond = resolve; });
    loadState = async () => {}; renderAmsAutoRefill();`,
    f.context,
  );
  const button = f.node('#ams-auto-refill-toggle');
  assert.equal(button.disabled, false);
  assert.match(f.node('#ams-refill-groups').textContent, /A1 ↔ A3/);
  assert.equal(button.attributes['aria-checked'], 'false');
  const update = vm.runInContext('toggleAmsAutoRefill()', f.context);
  assert.equal(button.disabled, true);
  assert.equal(button.attributes['aria-checked'], 'false');
  await vm.runInContext('toggleAmsAutoRefill()', f.context);
  assert.deepEqual(JSON.parse(vm.runInContext('JSON.stringify(calls)', f.context)), [
    { url: '/printer/commands', body: { type: 'amsAutoRefill', value: true } },
  ]);
  vm.runInContext(
    `UI.loading = new Promise(resolve => { finishPoll = () => { UI.loading = null; UI.printer.amsAutoRefill = false; resolve(); }; });`,
    f.context,
  );
  vm.runInContext('respond({ amsAutoRefill: true })', f.context);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(button.disabled, true);
  vm.runInContext('finishPoll()', f.context);
  await update;
  assert.equal(button.attributes['aria-checked'], 'true');
  assert.equal(button.disabled, false);
  vm.runInContext('UI.printer.fresh = false; renderAmsAutoRefill();', f.context);
  assert.equal(button.disabled, true);
  assert.match(f.node('#ams-auto-refill-status').textContent, /chưa nhận/i);
  assert.doesNotMatch(f.node('#ams-refill-groups').textContent, /A1.*A3/);
});

test('health page renders specific faults safely and labels stale reports explicitly', async () => {
  const f = await fixture();
  vm.runInContext(
    `UI.health = { status: 'unknown', faults: [{kind:'hms',code:'0700210000010086',title:'AMS',severity:'error',description:'<img src=x onerror=alert(1)>',url:'https://e.bambulab.com/?e=0700210000010086'}], checks:[{title:'Dữ liệu',status:'unknown',message:'Chưa có dữ liệu mới'}] }; renderHealth();`,
    f.context,
  );
  assert.match(f.node('#fault-list').innerHTML, /0700210000010086/);
  assert.match(f.node('#fault-list').innerHTML, /&lt;img/);
  assert.doesNotMatch(f.node('#fault-list').innerHTML, /<img/);
  assert.match(f.node('#health-summary').textContent, /Chưa xác minh/i);
  assert.match(f.node('#health-checks').innerHTML, /Chưa có dữ liệu mới/);
});

test('calibration requires confirmation and sends only chosen options', async () => {
  const f = await fixture();
  f.node('#calibration-motorNoise').checked = false;
  vm.runInContext(
    `calls=[]; confirmAction=async()=>false; api=async(u,o)=>{calls.push({u,o});return {message:'Đã gửi'};}; loadState=async()=>{}; toast=()=>{};`,
    f.context,
  );
  await vm.runInContext('calibratePrinter()', f.context);
  assert.equal(vm.runInContext('calls.length', f.context), 0);
  vm.runInContext('confirmAction=async()=>true;', f.context);
  await vm.runInContext('calibratePrinter()', f.context);
  const call = JSON.parse(vm.runInContext('JSON.stringify(calls[0])', f.context));
  assert.equal(call.u, '/printer/commands');
  assert.deepEqual(call.o.body, {
    type: 'calibration',
    confirmed: true,
    options: { bedLeveling: true, vibration: true, motorNoise: false },
  });
});

test('active calibration disables new print submission and explains the reason', async () => {
  const f = await fixture();
  vm.runInContext(
    `UI.printer.sdcard=true; UI.printer.maintenance={active:true,status:'awaiting_start',message:'Chờ máy'};`,
    f.context,
  );
  assert.equal(vm.runInContext('canPrint()', f.context), false);
  assert.match(vm.runInContext('printReadiness()', f.context), /hiệu chuẩn/i);
  vm.runInContext('renderHealth()', f.context);
  assert.equal(f.node('#calibration-start').disabled, true);
  assert.equal(f.node('#system-check').disabled, true);
});

test('old-filament heating stays clickable while the dialog reports printer status', async () => {
  const f = await fixture();
  vm.runInContext(
    `UI.printer.status = 'RUNNING'; UI.printer.nozzle = { current: 218 }; UI.printer.filamentChange = {status:'idle',active:false,message:'Chọn cuộn mới để bắt đầu.'}; renderFilamentChange();`,
    f.context,
  );
  assert.equal(f.node('#filament-start').disabled, false);
  assert.match(f.node('#filament-status').textContent, /Máy đang in.*Chờ bản in kết thúc/);
  assert.match(f.node('#filament-summary').textContent, /Máy đang in/);

  vm.runInContext(`UI.printer.status = 'FINISH'; renderFilamentChange();`, f.context);
  assert.equal(f.node('#filament-start').disabled, false);
  assert.match(f.node('#filament-status').textContent, /Chọn cuộn mới để bắt đầu/);

  vm.runInContext(`UI.printer.fresh = false; renderFilamentChange();`, f.context);
  assert.equal(f.node('#filament-start').disabled, false);
  assert.match(f.node('#filament-status').textContent, /Chờ dữ liệu mới/);
});

test('old-filament extrusion stays clickable with a stale report and blocks duplicate submissions', async () => {
  const f = await fixture();
  vm.runInContext(
    `UI.printer.fresh = false; UI.printer.filamentChange = {status:'ready_old',active:true,message:'Đầu phun đã đủ nhiệt.'}; renderFilamentChange();`,
    f.context,
  );
  assert.equal(f.node('#filament-next').dataset.filamentAction, 'pushOld');
  assert.equal(f.node('#filament-next').disabled, false);

  vm.runInContext(`UI.filamentSubmitting = true; renderFilamentChange();`, f.context);
  assert.equal(f.node('#filament-next').disabled, true);
});

test('paused AMS pullback exposes the purge controls', async () => {
  const f = await fixture();
  vm.runInContext(
    `UI.printer.status = 'PAUSE'; UI.printer.printError = 0x07008004; UI.printer.filamentChange = {status:'idle',active:false,pausedPullback:true}; renderFilamentChange();`,
    f.context,
  );
  vm.runInContext(`UI.filamentMode = 'purge'; renderFilamentChange();`, f.context);
  assert.equal(f.node('#filament-form').hidden, true);
  assert.equal(f.node('#filament-purge-form').hidden, false);
  assert.equal(f.node('#filament-purge-start').disabled, false);

  vm.runInContext(
    `UI.printer.filamentChange = {status:'ready_purge',mode:'purge',active:true,pausedPullback:true}; renderFilamentChange();`,
    f.context,
  );
  assert.equal(f.node('#filament-next').dataset.filamentAction, 'pushPurge');
  assert.equal(f.node('#filament-next').hidden, false);
  assert.equal(f.node('#filament-extra').hidden, true);
});

test('purge heating stays clickable when a paused printer reports an AMS error', async () => {
  const f = await fixture();
  vm.runInContext(
    `UI.printer.status = 'PAUSE'; UI.printer.printError = 0x07008006; UI.printer.filamentChange = {status:'idle',active:false,pausedPullback:false}; UI.filamentMode = 'purge'; renderFilamentChange();`,
    f.context,
  );
  assert.equal(f.node('#filament-purge-form').hidden, false);
  assert.equal(f.node('#filament-purge-start').disabled, false);

  vm.runInContext(`UI.filamentSubmitting = true; renderFilamentChange();`, f.context);
  assert.equal(f.node('#filament-purge-start').disabled, true);
});

test('Materials opens a dedicated retract dialog and submits its heating request', async () => {
  const f = await fixture();
  const html = await readFile(new URL('../server/views/index.html', import.meta.url), 'utf8');
  assert.match(html, /<button id="filament-retract-open"[^>]*>\s*Lùi sợi 10 mm\s*<\/button>/);
  vm.runInContext(
    f.source.slice(
      f.source.indexOf("$('#filament-open').addEventListener"),
      f.source.indexOf("$('#filament-camera-refresh').addEventListener"),
    ),
    f.context,
  );
  vm.runInContext(
    f.source.slice(
      f.source.indexOf("$('#filament-purge-form').addEventListener"),
      f.source.indexOf("$('#filament-clear-form').addEventListener"),
    ),
    f.context,
  );
  vm.runInContext(
    `UI.printer.status = 'PAUSE'; UI.printer.filamentChange = {status:'idle', active:false, loaded:true};
     calls=[]; sendFilamentAction=async(...args)=>calls.push(args); renderFilamentChange();`,
    f.context,
  );
  f.node('#filament-retract-open').listeners.click();
  assert.equal(f.node('#filament-dialog').open, true);
  assert.equal(f.node('#filament-title').textContent, 'Lùi sợi 10 mm');
  assert.equal(f.node('#filament-purge-form').hidden, false);
  assert.equal(f.node('#filament-next').hidden, true);
  f.node('#filament-purge-temp').value = '230';
  await f.node('#filament-purge-form').listeners.submit({ preventDefault() {} });
  assert.deepEqual(JSON.parse(vm.runInContext('JSON.stringify(calls)', f.context)), [
    ['startRetract', { temperature: 230 }],
  ]);
});

test('the dedicated retract workflow offers reverse motion after heating', async () => {
  const f = await fixture();
  vm.runInContext(
    `UI.printer.status = 'PAUSE'; UI.printer.filamentChange = {status:'heating_purge',mode:'retract',active:true,loaded:true}; renderFilamentChange();`,
    f.context,
  );
  const retract = f.node('#filament-next');
  assert.equal(retract.hidden, true);

  vm.runInContext(
    `UI.printer.filamentChange.status = 'ready_purge'; renderFilamentChange();`,
    f.context,
  );
  assert.equal(retract.hidden, false);
  assert.equal(retract.disabled, false);
  assert.equal(retract.textContent, 'Lùi sợi 10 mm');
  assert.equal(retract.dataset.filamentAction, 'retractPurge');

  vm.runInContext(`UI.printer.filamentChange.loaded = false; renderFilamentChange();`, f.context);
  assert.equal(retract.hidden, true);

  vm.runInContext(
    `UI.printer.filamentChange.mode = 'purge'; UI.printer.filamentChange.loaded = true; renderFilamentChange();`,
    f.context,
  );
  assert.equal(retract.dataset.filamentAction, 'pushPurge');
  assert.equal(f.node('#filament-extra').hidden, true);
});

test('Materials opens an unload dialog and only offers the pull after the nozzle is hot', async () => {
  const f = await fixture();
  const html = await readFile(new URL('../server/views/index.html', import.meta.url), 'utf8');
  assert.match(html, /<button id="filament-unload-open"[^>]*>\s*Unload cuộn\s*<\/button>/);
  vm.runInContext(
    f.source.slice(
      f.source.indexOf("$('#filament-open').addEventListener"),
      f.source.indexOf("$('#filament-camera-refresh').addEventListener"),
    ),
    f.context,
  );
  vm.runInContext(
    f.source.slice(
      f.source.indexOf("$('#filament-purge-form').addEventListener"),
      f.source.indexOf("$('#filament-clear-form').addEventListener"),
    ),
    f.context,
  );
  vm.runInContext(
    `UI.printer.status = 'IDLE'; UI.printer.filamentChange = {status:'idle', active:false, loaded:true};
     calls=[]; sendFilamentAction=async(...args)=>calls.push(args); renderFilamentChange();`,
    f.context,
  );
  f.node('#filament-unload-open').listeners.click();
  assert.equal(f.node('#filament-dialog').open, true);
  assert.equal(f.node('#filament-title').textContent, 'Unload cuộn');
  assert.equal(f.node('#filament-purge-form').hidden, false);
  assert.equal(f.node('#filament-form').hidden, true);
  assert.match(f.node('#filament-status').textContent, /tháo cuộn/);
  f.node('#filament-purge-temp').value = '215';
  await f.node('#filament-purge-form').listeners.submit({ preventDefault() {} });
  assert.deepEqual(JSON.parse(vm.runInContext('JSON.stringify(calls)', f.context)), [
    ['startUnload', { temperature: 215 }],
  ]);
  vm.runInContext(
    `UI.printer.filamentChange = {status:'ready_unload', mode:'unload', active:true, loaded:true}; renderFilamentChange();`,
    f.context,
  );
  assert.equal(f.node('#filament-next').hidden, false);
  assert.equal(f.node('#filament-next').textContent, 'Unload cuộn');
  assert.equal(f.node('#filament-next').dataset.filamentAction, 'confirmUnload');
  vm.runInContext(`UI.printer.filamentChange.loaded = false; renderFilamentChange();`, f.context);
  assert.equal(f.node('#filament-next').hidden, true);
});

test('stuck-nozzle control heats before moving and stays locked while printing', async () => {
  const f = await fixture();
  const html = await readFile(new URL('../server/views/index.html', import.meta.url), 'utf8');
  assert.match(html, /id="filament-clear-open"/);
  assert.match(html, /id="filament-clear-temp"/);
  vm.runInContext(
    `UI.printer.nozzle = { current: 32, target: 0 }; UI.printer.filamentChange = {status:'idle',active:false,message:'Chọn cuộn mới để bắt đầu.'}; UI.filamentMode = 'clear'; renderFilamentChange();`,
    f.context,
  );
  assert.equal(f.node('#filament-clear-form').hidden, false);
  assert.equal(f.node('#filament-form').hidden, true);
  assert.equal(f.node('#filament-clear-start').disabled, false);
  assert.match(f.node('#filament-status').textContent, /cửa/);
  assert.equal(f.node('#filament-purge-camera').hidden, false);

  vm.runInContext(`UI.printer.status = 'RUNNING'; renderFilamentChange();`, f.context);
  assert.equal(f.node('#filament-clear-start').disabled, true);
  assert.match(f.node('#filament-status').textContent, /Máy đang in/);

  vm.runInContext(`UI.printer.status = 'PAUSE'; renderFilamentChange();`, f.context);
  assert.equal(f.node('#filament-clear-start').disabled, false);
  assert.match(f.node('#filament-status').textContent, /cửa/);
  assert.doesNotMatch(f.node('#filament-status').textContent, /tạm dừng/);

  vm.runInContext(
    `UI.printer.status = 'IDLE'; UI.printer.filamentChange = {status:'moving_clear',mode:'clear',active:true,message:'Đang đưa đầu phun ra cửa.'}; renderFilamentChange();`,
    f.context,
  );
  assert.equal(f.node('#filament-clear-open').textContent, 'Xem đầu phun');
  assert.equal(f.node('#filament-cancel').hidden, true);
  assert.equal(f.node('#filament-next').hidden, true);
  assert.match(f.node('#filament-summary').textContent, /Đang đưa đầu phun ra cửa/);
});

test('a fresh temperature without fresh fault fields never renders a healthy fault list', async () => {
  const f = await fixture();
  vm.runInContext(
    `UI.printer.healthFresh=false; UI.health={status:'unknown',faults:[],lastReport:'2026-11-08T05:00:00Z'}; renderHealth();`,
    f.context,
  );
  assert.match(f.node('#fault-list').innerHTML, /Cần dữ liệu mới/);
  assert.match(f.node('#health-updated').textContent, /Dữ liệu cũ/);
});

test('diagnostics has a dedicated page, visible fault banner and an explicit calibration form', async () => {
  const html = await readFile(new URL('../server/views/index.html', import.meta.url), 'utf8');
  for (const id of [
    'page-health',
    'fault-banner',
    'health-checks',
    'fault-list',
    'diagnostics-run',
    'calibration-form',
    'system-check',
  ])
    assert.match(html, new RegExp(`id="${id}"`));
});
