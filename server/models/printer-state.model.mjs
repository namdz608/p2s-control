const blocked = new Set(['__proto__', 'constructor', 'prototype']);
const object = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
export function mergeReport(base, delta) {
  const result = object(base) ? { ...base } : {};
  for (const [key, value] of Object.entries(delta ?? {})) {
    if (blocked.has(key)) continue;
    if (object(value)) result[key] = mergeReport(result[key], value);
    else if (Array.isArray(value))
      result[key] = value.map((item) => (object(item) ? mergeReport({}, item) : item));
    else result[key] = value;
  }
  return result;
}
const number = (value) =>
  value === undefined || value === null || value === '' || !Number.isFinite(Number(value))
    ? null
    : Number(value);
const array = (value) => (Array.isArray(value) ? value : []);
export function readExtruder(device) {
  const extruder = device?.extruder;
  if (!Number.isInteger(extruder?.state) || (extruder.state & 15) !== 1) return null;
  const info = extruder.info?.find?.((entry) => entry?.id === 0);
  if (!Number.isInteger(info?.info) || !Number.isInteger(info.snow)) return null;
  const ams = (info.snow >> 8) & 255;
  const slot = info.snow & 255;
  return {
    loaded: (info.info & 2) !== 0,
    direction: (info.info >> 11) & 3,
    busy: (extruder.state & (1 << 19)) !== 0,
    source: slot === 255 ? null : ams >= 254 ? 'external' : `${ams}:${slot}`,
    ams,
    slot,
  };
}
export function activeFilament(print, units, extruder, trayNow) {
  if (extruder ? !extruder.loaded || !extruder.source : trayNow == null || trayNow === 255)
    return null;
  if (extruder?.source === 'external' || (!extruder && trayNow === 254)) {
    const virtual = [print?.vir_slot].flat();
    const tray =
      virtual.find((item) => Number(item?.id) === (extruder?.ams ?? 255)) ??
      virtual.find((item) => [254, 255].includes(Number(item?.id))) ??
      print?.vt_tray;
    return { source: 'external', type: typeof tray?.tray_type === 'string' ? tray.tray_type : '' };
  }
  const ht = trayNow >= 128 && trayNow < 136;
  const amsId = extruder?.ams ?? (ht ? trayNow : Math.floor(trayNow / 4));
  const trayId = extruder?.slot ?? (ht ? 0 : trayNow % 4);
  const unit = units.find((item) => Number(item.id) === amsId);
  const tray = unit?.trays.find((item) => Number(item.id) === trayId);
  return tray
    ? { source: 'ams', amsId, trayId, type: typeof tray.type === 'string' ? tray.type : '' }
    : null;
}
function usbSpaceFrom(source) {
  if (!object(source)) return null;
  const total = number(source.tl_external_total_kb);
  const free = number(source.tl_external_free_kb);
  if (total === null || free === null || total <= 0 || free < 0 || free > total) return null;
  return { totalBytes: Math.round(total * 1024), freeBytes: Math.round(free * 1024) };
}
export function amsRefillReport(print) {
  if (Array.isArray(print?.RefillInfo)) return { chains: print.RefillInfo };
  const extruder = array(print?.device?.extruder?.info).find((item) => item?.id === 0);
  if (extruder) return { masks: array(extruder.filam_bak) };
  return Array.isArray(print?.filam_bak) ? { masks: print.filam_bak } : null;
}
function amsRefillGroups(report, units) {
  if (!report) return null;
  const { chains, masks } = report;

  const slots = units
    .flatMap((unit) =>
      unit.trays.map((tray) => ({ amsId: Number(unit.id), trayId: Number(tray.id) })),
    )
    .filter(
      ({ amsId, trayId }) =>
        Number.isInteger(amsId) &&
        amsId >= 0 &&
        amsId <= 255 &&
        Number.isInteger(trayId) &&
        trayId >= 0 &&
        trayId < 4,
    );
  if (chains) {
    const byPosition = new Map(slots.map((slot) => [slot.amsId * 256 + slot.trayId, slot]));
    return chains
      .map((chain) =>
        [...new Set(array(chain?.spool).map((spool) => spool?.pos))]
          .map((position) => byPosition.get(position))
          .filter(Boolean),
      )
      .filter((group) => group.length > 1);
  }
  // P2S firmware reports one bitmask per native group. AMS HT starts at bit 16.
  const legacySlots = slots.filter(
    ({ amsId, trayId }) => amsId < 4 || (amsId >= 128 && amsId < 136 && trayId === 0),
  );
  return [...new Set(masks)]
    .filter((mask) => Number.isInteger(mask) && mask >= -0x80000000 && mask <= 0xffffffff)
    .map((mask) =>
      legacySlots.filter(
        ({ amsId, trayId }) => (mask & (1 << (amsId < 4 ? amsId * 4 + trayId : amsId - 112))) !== 0,
      ),
    )
    .filter((group) => group.length > 1);
}
export function summarize(raw, refill = amsRefillReport(raw.print)) {
  const p = raw.print ?? {};
  const ams = array(p.ams?.ams).map((unit) => ({
    id: String(unit.id),
    humidity: number(unit.humidity_raw),
    humidityLevel: number(unit.humidity),
    temperature: number(unit.temp),
    trays: array(unit.tray).map((tray) => ({
      id: String(tray.id),
      type: tray.tray_type || '',
      name: tray.tray_sub_brands || tray.tray_type || 'Trống',
      color: /^[\dA-Fa-f]{8}$/.test(tray.tray_color ?? '')
        ? `#${tray.tray_color.slice(0, 6)}`
        : '#70777d',
      remaining:
        number(tray.remain) !== null && Number(tray.remain) >= 0 ? Number(tray.remain) : null,
      weight: number(tray.tray_weight),
      nozzleMin: number(tray.nozzle_temp_min),
      nozzleMax: number(tray.nozzle_temp_max),
    })),
  }));
  return {
    status: typeof p.gcode_state === 'string' ? p.gcode_state : 'UNKNOWN',
    task: p.subtask_name || null,
    activeFile: typeof p.gcode_file === 'string' ? p.gcode_file : null,
    progress: number(p.mc_percent),
    remaining: number(p.mc_remaining_time),
    layer: number(p.layer_num),
    totalLayers: number(p.total_layer_num),
    nozzle: { current: number(p.nozzle_temper), target: number(p.nozzle_target_temper) },
    bed: { current: number(p.bed_temper), target: number(p.bed_target_temper) },
    chamber: number(p.device?.ctc?.info?.temp ?? p.chamber_temper),
    speed: number(p.spd_lvl),
    wifi: typeof p.wifi_signal === 'string' ? p.wifi_signal : null,
    light: array(p.lights_report).find((item) => item.node === 'chamber_light')?.mode === 'on',
    sdcard: typeof p.sdcard === 'boolean' ? p.sdcard : null,
    usbSpace: usbSpaceFrom(p.ipcam) ?? usbSpaceFrom(p.device?.cam),
    printError: number(p.print_error),
    hms: array(p.hms)
      .filter(object)
      .map((item) => ({ attr: item.attr, code: item.code })),
    ams,
    amsRefillGroups: amsRefillGroups(refill, ams),
  };
}
