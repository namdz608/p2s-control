import { randomUUID } from 'node:crypto';
import { AppError } from '../errors/app-error.mjs';
import { printerFaults } from '../models/printer-health.model.mjs';
import { makeCommand } from './printer-command.service.mjs';

const resting = new Set(['IDLE', 'FINISH', 'FAILED']);
const inactive = new Set(['idle', 'completed', 'cancelled']);
const startingModes = new Map([
  ['start', 'change'],
  ['startPurge', 'purge'],
  ['startRetract', 'retract'],
  ['startClear', 'clear'],
  ['startUnload', 'unload'],
]);
const purgeModes = new Set(['purge', 'retract']);
const purgeMotion = new Set(['pushing_purge', 'retracting_purge']);
const motion = new Set([
  'pushing_old',
  'unloading',
  'loading',
  'pushing_new',
  'unloading_spool',
  ...purgeMotion,
  'moving_clear',
]);
const telemetryFields = ['ams_status', 'extruder_state', 'extruder_info'];
const temperature = (value) => Number.isInteger(value) && value >= 170 && value <= 300;
const doorSweep =
  [
    'G90',
    'G1 Z200 F1200',
    'G1 X128 Y40 F6000',
    'G1 Z120 F800',
    'G1 X70 F2400',
    'G1 X186 F2400',
    'G1 X128 F2400',
    'G1 Y70 F2400',
    'G1 Y40 F2400',
  ].join('\n') + '\n';
const purgeAtTemperature = (current, target) =>
  Number.isFinite(current) && current >= 170 && Math.abs(current - target) <= 3;
// The busy bit stays set during this stalled AMS step. Motor direction is checked separately.
const pausedPullback = (raw) =>
  raw?.gcode_state === 'PAUSE' && raw.print_error === 0x07008004 && raw.ams_status === 0x104;
const purgeTimeouts = {
  awaiting_purge_heat: 15000,
  ready_purge: 60000,
  pushing_purge: 15000,
  retracting_purge: 15000,
  restoring_purge: 20000,
  awaiting_clear_heat: 15000,
  heating_clear: 240000,
  moving_clear: 45000,
};
const purgeFaults = (state, stalled) =>
  printerFaults(state).some(
    (fault) =>
      fault.severity === 'error' &&
      fault.code !== '0300110000020002' &&
      !(stalled && (fault.code === '07008004' || /^07002[0-3]0000020011$/.test(fault.code))),
  );
const verifiedSteps = {
  ready_old: 'Đầu phun đủ nhiệt cho sợi cũ',
  verify_old: 'Đầu đùn đã dừng đẩy sợi cũ',
  unloading: 'Đã xác nhận nhựa cũ ra',
  waiting_external: 'Đã rút sợi cũ',
  waiting_ams_swap: 'Đã rút sợi cũ',
  loading: 'Đã rút sợi cũ',
  verify_new: 'Đã nạp sợi mới',
  ready_new: 'Đầu phun đủ nhiệt để đẩy thêm',
  ready_purge: 'Đầu phun đủ nhiệt để đùn',
  ready_unload: 'Đầu phun đủ nhiệt để unload cuộn',
  unloading_spool: 'Đã gửi lệnh rút sợi',
};
const messages = {
  idle: 'Chọn cuộn mới để bắt đầu.',
  heating_old: 'Đang nung đầu phun cho sợi cũ.',
  ready_old: 'Đã đủ nhiệt. Kiểm tra đầu phun ở trên máng xả rồi bấm Đẩy sợi cũ.',
  pushing_old: 'Đang chờ máy xác nhận đã đẩy sợi cũ.',
  verify_old: 'Kiểm tra nhựa cũ đã ra khỏi đầu phun rồi xác nhận để rút sợi cũ.',
  unloading: 'Đang rút sợi cũ. Với cuộn ngoài, làm theo hướng dẫn trên màn hình máy.',
  waiting_external: 'Đưa sợi mới từ cuộn ngoài vào ống PTFE rồi xác nhận để máy nạp.',
  waiting_ams_swap: 'Thay cuộn trong khay AMS đã chọn rồi xác nhận để máy nạp.',
  loading: 'Đang nạp sợi mới. Với cuộn ngoài, làm theo hướng dẫn trên màn hình máy.',
  verify_new: 'Kiểm tra nhựa mới ra đều rồi bấm Hoàn tất. Có thể đẩy thêm nếu còn lẫn màu cũ.',
  heating_new: 'Đang nung đầu phun để đẩy thêm sợi mới.',
  ready_new: 'Đã đủ nhiệt. Kiểm tra đầu phun ở trên máng xả rồi bấm Đẩy sợi mới.',
  pushing_new: 'Đang chờ máy xác nhận đã đẩy thêm sợi mới.',
  awaiting_purge_heat: 'Đã gửi yêu cầu. Đang chờ P2S xác nhận nhiệt độ mục tiêu.',
  heating_purge: 'P2S đã nhận nhiệt độ mục tiêu. Đang nung đầu phun.',
  ready_purge: 'Đã đủ nhiệt. Kiểm tra đầu phun ở trên máng xả qua camera trước khi thao tác.',
  pushing_purge: 'Đang chờ máy báo kết thúc nhịp đùn.',
  retracting_purge: 'Đang chờ máy báo kết thúc nhịp lùi sợi.',
  restoring_purge: 'Đang trả nhiệt độ mục tiêu về mức trước khi nung.',
  awaiting_clear_heat: 'Đã gửi yêu cầu nung. Đang chờ P2S xác nhận nhiệt độ.',
  heating_clear: 'Đang nung đầu phun. Đủ nhiệt sẽ đưa đầu phun ra cửa và di chuyển quanh đó.',
  moving_clear: 'Đầu phun đã đủ nhiệt. Đang đưa ra cửa.',
  heating_unload: 'Đang nung đầu phun để rút sợi đang kẹp.',
  ready_unload: 'Đã đủ nhiệt. Kiểm tra đầu phun ở trên máng xả rồi bấm Unload cuộn.',
  unloading_spool: 'Đang rút sợi về khay. Với cuộn ngoài, làm theo hướng dẫn trên màn hình máy.',
  parked_clear:
    'Đầu phun đã ra phía cửa và vẫn đang nóng. Kéo nhựa cũ, rồi bấm Kết thúc để tắt gia nhiệt.',
  cooling: 'Đang chờ máy xác nhận đã tắt gia nhiệt.',
  completed: 'Đã hoàn tất đổi filament.',
  cancelled: 'Đã kết thúc thao tác đổi filament.',
  uncertain:
    'Chưa xác nhận được trạng thái. Kiểm tra trực tiếp trên P2S trước khi kết thúc thao tác.',
};

function readExtruder(device) {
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

function resolveTarget(source, raw) {
  if (source === 'external') {
    const trays = Array.isArray(raw.vir_slot) ? raw.vir_slot : [raw.vir_slot];
    const external =
      trays.find((tray) => String(tray?.id) === '255') ??
      trays.find((tray) => String(tray?.id) === '254');
    const ams = Number(external?.id ?? 255);
    return { ams, slot: 0, target: ams };
  }
  const match = typeof source === 'string' && /^(0|[1-9]\d{0,2}):([0-3])$/.exec(source);
  const ams = Number(match?.[1]);
  const slot = Number(match?.[2]);
  const unit = raw.ams?.ams?.find?.((item) => String(item.id) === String(ams));
  if (
    !match ||
    !(ams < 16 || (ams >= 128 && ams <= 135 && slot === 0)) ||
    !unit?.tray?.some?.((item) => Number(item.id) === slot && item.tray_type)
  )
    throw new AppError('Chọn khay AMS đã khai báo vật liệu hoặc chọn cuộn ngoài.');
  return { ams, slot, target: ams < 16 ? ams * 4 + slot : ams };
}

export class PrinterFilamentService {
  constructor(printer) {
    this.printer = printer;
    this.state = { status: 'idle' };
  }

  get active() {
    return !inactive.has(this.state.status);
  }

  snapshot() {
    const extruder = readExtruder(this.printer.raw.print?.device);
    return {
      ...this.state,
      active: this.active,
      message: this.message ?? messages[this.state.status],
      loaded: extruder?.loaded ?? null,
      currentSource: extruder?.source ?? null,
      pausedPullback: pausedPullback(this.printer.raw.print),
    };
  }

  set(status, message) {
    clearTimeout(this.timer);
    this.state = { ...this.state, status };
    if (verifiedSteps[status]) this.state.lastVerified = verifiedSteps[status];
    this.message = message;
    if (this.active && status !== 'uncertain' && status !== 'parked_clear') {
      this.timer = setTimeout(() => void this.expire(), purgeTimeouts[status] ?? 180000);
      this.timer.unref();
    }
  }

  interrupt(message) {
    if (this.active) this.set('uncertain', message);
  }

  async expire() {
    if (purgeModes.has(this.state.mode)) {
      if (this.state.status !== 'restoring_purge') {
        try {
          const retracting = this.state.status === 'retracting_purge';
          const { state } = this.checkIdle({
            purge: true,
            faults: false,
            allowStalledPullback: this.state.mode !== 'retract' && !retracting,
          });
          const pendingMotion = purgeMotion.has(this.state.status);
          const pendingHeat = this.state.status === 'awaiting_purge_heat';
          await this.restorePurge(
            state,
            pendingMotion ? 'uncertain' : 'cancelled',
            pendingMotion
              ? `Hết thời gian chờ máy xác nhận nhịp ${retracting ? 'lùi sợi' : 'đùn'}. Kiểm tra P2S trước khi thử lại.`
              : pendingHeat
                ? 'P2S chưa xác nhận nhiệt độ yêu cầu. Kiểm tra trạng thái máy trước khi thử lại.'
                : 'Hết thời gian chờ. Đã kết thúc thao tác filament.',
          );
          return;
        } catch {
          // The printer may have taken ownership of the heater again.
        }
      }
      this.interrupt(
        this.state.status === 'restoring_purge' && this.purgeRestoreNeedsProof
          ? 'P2S chưa xác nhận thay đổi nhiệt độ. Kiểm tra nhiệt độ mục tiêu trước khi thử lại.'
          : 'Hết thời gian chờ phản hồi. Kiểm tra vị trí đầu phun và nhiệt độ trên P2S.',
      );
      return;
    }
    if (this.state.mode === 'clear' && this.state.status === 'moving_clear') {
      this.interrupt('Hết thời gian chờ xác nhận di chuyển. Kiểm tra vị trí đầu phun trên P2S.');
      return;
    }
    try {
      if (this.state.status !== 'cooling' && !motion.has(this.state.status)) {
        this.checkIdle({ faults: false, clear: this.state.mode === 'clear' });
        await this.cool(
          'cancelled',
          this.state.mode === 'clear' ? 'Hết thời gian nung. Đã tắt gia nhiệt.' : undefined,
        );
        return;
      }
    } catch {
      // A disconnected or busy printer may still have a command in progress.
    }
    this.interrupt(
      this.state.mode === 'clear'
        ? 'Quá thời gian chờ. Kiểm tra nhiệt độ và vị trí đầu phun trên P2S.'
        : 'Quá thời gian chờ. Kiểm tra trực tiếp đầu phun và trạng thái đổi sợi trên P2S.',
    );
  }

  checkIdle({ faults = true, purge = false, clear = false, allowStalledPullback = true } = {}) {
    this.printer.assertReady();
    const state = this.printer.snapshot();
    const raw = this.printer.raw.print ?? {};
    const extruder = readExtruder(raw.device);
    if (
      state.configPending ||
      state.jobPending ||
      state.maintenance.active ||
      this.printer.queueActive
    )
      throw new AppError('Đợi tác vụ hiện tại kết thúc trước khi đổi filament.', 409);
    if (!this.telemetryFresh(state) || !extruder)
      throw new AppError(
        'Cần dữ liệu mới về đầu đùn và AMS từ P2S. Chạy kiểm tra kết nối rồi thử lại.',
        409,
      );
    const stalled = purge && allowStalledPullback && pausedPullback(raw);
    const pausedClear = clear && state.status === 'PAUSE';
    if (
      !(resting.has(state.status) || (purge && state.status === 'PAUSE') || pausedClear) ||
      extruder.direction ||
      (!stalled && !pausedClear && (extruder.busy || ![0, 3].includes(raw.ams_status >> 8)))
    )
      throw new AppError('Máy đang bận hoặc đang đẩy filament. Đợi máy rảnh rồi thử lại.', 409);
    const blocked = purge
      ? purgeFaults(state, stalled)
      : printerFaults(state).some((fault) => fault.severity === 'error');
    if (faults && blocked) throw new AppError('Xử lý lỗi trên P2S trước khi đổi filament.', 409);
    return { state, raw, extruder };
  }

  telemetryFresh(state) {
    return state.healthFresh && telemetryFields.every((field) => state.fieldFresh[field]);
  }

  async send(status, command, fields) {
    const payload = { print: { command, sequence_id: String(++this.printer.sequence), ...fields } };
    this.packet = payload.print;
    this.observedAction = false;
    this.accepted = false;
    this.observedTemperature = false;
    this.observedSource = false;
    this.observedAms = false;
    this.set(status);
    try {
      await this.printer.publish(payload);
    } catch (error) {
      if (this.packet === payload.print)
        this.interrupt('Gửi lệnh chưa được xác nhận. Kiểm tra trực tiếp trên P2S.');
      throw error;
    }
  }

  heat(status, value) {
    const { command, param } = makeCommand({ type: 'nozzle', value, confirmed: true }, 0).print;
    return this.send(status, command, { param });
  }

  async cool(status, message) {
    this.afterCooling = status;
    this.coolingMessage = message;
    await this.heat('cooling', 0);
    if (this.state.status === 'cooling') await this.printer.pushall().catch(() => {});
  }

  load() {
    const { ams, slot, target } = this.target;
    return this.send('loading', 'ams_change_filament', {
      ams_id: ams,
      slot_id: slot,
      target,
      curr_temp: this.state.oldTemp,
      tar_temp: this.state.newTemp,
    });
  }

  newFilamentLoaded(extruder) {
    return (
      extruder.loaded &&
      extruder.source === this.state.source &&
      (this.state.source !== 'external' || extruder.ams === this.target.ams)
    );
  }

  async command(input) {
    if (input.confirmed !== true) throw new AppError('Cần xác nhận thao tác đổi filament.');
    if (this.state.status === 'uncertain' && input.action !== 'cancel')
      throw new AppError('Kiểm tra trạng thái máy trước khi kết thúc thao tác hiện tại.', 409);
    this.printer.assertReady();
    const mode = startingModes.get(input.action) ?? this.state.mode;
    const purge = purgeModes.has(mode);
    const clear = mode === 'clear';
    const unload = mode === 'unload';
    const report = this.printer.snapshot();
    if (
      !this.telemetryFresh(report) ||
      ((purge || clear || unload) && !report.fieldFresh.nozzle_target_temper)
    )
      await this.printer.refreshStatus(10000, [
        'gcode_state',
        'print_error',
        'hms',
        ...telemetryFields,
        ...(purge || clear || unload ? ['nozzle_target_temper'] : []),
      ]);
    if (unload) return this.commandUnload(input);
    if (purge) return this.commandPurge(input);
    if (clear) return this.commandClear(input);
    if (input.action === 'start') {
      if (this.active) throw new AppError('Đang có một thao tác đổi filament.', 409);
      const { raw, extruder } = this.checkIdle();
      if (!extruder.loaded || !extruder.source)
        throw new AppError('Máy cần còn kẹp sợi cũ mới chạy được chu trình đẩy cũ trước.', 409);
      if (!temperature(input.oldTemp) || !temperature(input.newTemp))
        throw new AppError('Nhập nhiệt độ phù hợp với từng cuộn, từ 170 đến 300 °C.');
      const target = resolveTarget(input.source, raw);
      this.target = target;
      this.oldSource = extruder.source;
      this.state = {
        id: randomUUID(),
        source: input.source,
        oldTemp: input.oldTemp,
        newTemp: input.newTemp,
      };
      await this.heat('heating_old', input.oldTemp);
      return this.snapshot();
    }

    if (!this.active || input.id !== this.state.id)
      throw new AppError('Thao tác đã thay đổi. Tải lại trạng thái đổi filament.', 409);
    const status = this.state.status;
    const unexpected = () =>
      new AppError('Thao tác không phù hợp với bước hiện tại. Kiểm tra trạng thái máy.', 409);
    if (input.action === 'cancel' && !motion.has(status) && status !== 'cooling') {
      this.checkIdle({ faults: false });
      await this.cool('cancelled');
      return this.snapshot();
    }
    const { state, extruder } = this.checkIdle();
    switch (input.action) {
      case 'pushOld':
      case 'pushNew': {
        const old = input.action === 'pushOld';
        if (status === 'heating_old' || status === 'heating_new')
          throw new AppError('Đầu phun chưa đủ nhiệt.', 409);
        if (status !== (old ? 'ready_old' : 'ready_new')) throw unexpected();
        const expectedTemp = old ? this.state.oldTemp : this.state.newTemp;
        const matches = old
          ? extruder.loaded && extruder.source === this.oldSource
          : this.newFilamentLoaded(extruder);
        if (!matches)
          throw new AppError('Nguồn filament ở đầu đùn đã thay đổi. Kiểm tra P2S.', 409);
        if (
          !state.fieldFresh.nozzle_temper ||
          !state.fieldFresh.nozzle_target_temper ||
          state.nozzle.target !== expectedTemp ||
          Math.abs(state.nozzle.current - expectedTemp) > 3
        )
          throw new AppError('Đầu phun chưa đủ nhiệt hoặc nhiệt độ đã thay đổi.', 409);
        await this.send(old ? 'pushing_old' : 'pushing_new', 'set_extrusion_length', {
          extruder_index: 0,
          length: 10,
        });
        break;
      }
      case 'confirmOld':
        if (status !== 'verify_old' || !extruder.loaded || extruder.source !== this.oldSource)
          throw unexpected();
        await this.send('unloading', 'ams_change_filament', {
          ams_id: extruder.ams,
          slot_id: 255,
          target: 255,
          curr_temp: this.state.oldTemp,
          tar_temp: this.state.oldTemp,
        });
        break;
      case 'loadExternal':
        if (
          status !== 'waiting_external' ||
          (extruder.loaded && extruder.source && extruder.source !== 'external')
        )
          throw unexpected();
        await this.load();
        break;
      case 'loadAms':
        if (status !== 'waiting_ams_swap' || extruder.loaded) throw unexpected();
        this.target = resolveTarget(this.state.source, this.printer.raw.print);
        await this.load();
        break;
      case 'heatMore':
        if (status !== 'verify_new' || !this.newFilamentLoaded(extruder)) throw unexpected();
        await this.heat('heating_new', this.state.newTemp);
        break;
      case 'finish':
        if (status !== 'verify_new' || !this.newFilamentLoaded(extruder)) throw unexpected();
        await this.cool('completed');
        break;
      default:
        throw unexpected();
    }
    return this.snapshot();
  }

  async commandUnload(input) {
    const status = this.state.status;
    const invalid = () => new AppError('Thao tác không phù hợp với bước unload hiện tại.', 409);
    if (input.action === 'startUnload') {
      if (this.active) throw new AppError('Đang có một thao tác filament.', 409);
      const { extruder } = this.checkIdle();
      if (!extruder.loaded || !extruder.source)
        throw new AppError('Đầu đùn phải còn kẹp sợi trước khi unload cuộn.', 409);
      if (!temperature(input.temperature)) throw new AppError('Nhập nhiệt độ từ 170 đến 300 °C.');
      this.oldSource = extruder.source;
      this.state = {
        id: randomUUID(),
        mode: 'unload',
        temperature: input.temperature,
        source: extruder.source,
      };
      await this.heat('heating_unload', input.temperature);
      return this.snapshot();
    }
    if (!this.active || input.id !== this.state.id)
      throw new AppError('Thao tác đã thay đổi. Tải lại trạng thái đổi filament.', 409);
    if (input.action === 'cancel' && !motion.has(status) && status !== 'cooling') {
      this.checkIdle({ faults: false });
      await this.cool('cancelled', 'Đã kết thúc thao tác unload cuộn.');
      return this.snapshot();
    }
    if (input.action !== 'confirmUnload') throw invalid();
    if (status === 'heating_unload') throw new AppError('Đầu phun chưa đủ nhiệt.', 409);
    if (status !== 'ready_unload') throw invalid();
    const { state, extruder } = this.checkIdle();
    if (!extruder.loaded || extruder.source !== this.oldSource)
      throw new AppError('Nguồn filament ở đầu đùn đã thay đổi. Kiểm tra P2S.', 409);
    if (
      !state.fieldFresh.nozzle_temper ||
      !state.fieldFresh.nozzle_target_temper ||
      state.nozzle.target !== this.state.temperature ||
      Math.abs(state.nozzle.current - this.state.temperature) > 3
    )
      throw new AppError('Đầu phun chưa đủ nhiệt hoặc nhiệt độ đã thay đổi.', 409);
    await this.send('unloading_spool', 'ams_change_filament', {
      ams_id: extruder.ams,
      slot_id: 255,
      target: 255,
      curr_temp: this.state.temperature,
      tar_temp: this.state.temperature,
    });
    return this.snapshot();
  }

  async commandClear(input) {
    const status = this.state.status;
    const invalid = () =>
      new AppError('Thao tác không phù hợp với bước đưa đầu phun hiện tại.', 409);
    if (input.action === 'startClear') {
      if (this.active) throw new AppError('Đang có một thao tác filament.', 409);
      this.checkIdle({ faults: false, clear: true });
      if (!temperature(input.temperature)) throw new AppError('Nhập nhiệt độ từ 170 đến 300 °C.');
      this.clearHeatSeen = false;
      this.clearMoveSent = false;
      this.state = { id: randomUUID(), mode: 'clear', temperature: input.temperature };
      await this.heat('awaiting_clear_heat', input.temperature);
      if (this.state.status === 'awaiting_clear_heat') void this.printer.pushall().catch(() => {});
      return this.snapshot();
    }
    if (!this.active || input.id !== this.state.id)
      throw new AppError('Thao tác đã thay đổi. Tải lại trạng thái đổi filament.', 409);
    if (input.action === 'cancel') {
      if (status === 'moving_clear')
        throw new AppError('Đầu phun đang di chuyển. Đợi máy xác nhận rồi mới tắt gia nhiệt.', 409);
      if (status === 'cooling') throw invalid();
      this.checkIdle({ faults: false, clear: true });
      await this.cool('cancelled', 'Đã tắt gia nhiệt.');
      return this.snapshot();
    }
    throw invalid();
  }

  async observeClear(delta, snapshot, rejected) {
    const status = this.state.status;
    const raw = this.printer.raw.print ?? {};
    if (delta.nozzle_target_temper === this.state.temperature) this.clearHeatSeen = true;
    const leftIdle =
      Boolean(delta.gcode_state) &&
      !resting.has(delta.gcode_state) &&
      delta.gcode_state !== 'PAUSE';
    if (rejected || leftIdle) {
      this.interrupt(
        leftIdle
          ? 'Máy đã rời trạng thái rảnh. Không di chuyển đầu phun. Kiểm tra P2S.'
          : 'P2S từ chối lệnh hoặc báo lỗi. Kiểm tra đầu phun trước khi thử lại.',
      );
      return;
    }
    if (status === 'cooling' && delta.nozzle_target_temper === 0) {
      this.set(this.afterCooling, this.coolingMessage);
      return;
    }
    if (status !== 'awaiting_clear_heat' && status !== 'heating_clear') {
      if (status === 'moving_clear' && this.accepted)
        this.set(
          'parked_clear',
          'Đầu phun đã ra phía cửa và vẫn đang nóng. Kéo nhựa cũ, rồi bấm Kết thúc để tắt gia nhiệt.',
        );
      return;
    }
    if (Number.isFinite(delta.nozzle_temper)) this.observedTemperature = true;
    if (!(this.clearHeatSeen && raw.nozzle_target_temper === this.state.temperature)) {
      if (status === 'heating_clear')
        this.interrupt('P2S đã thay đổi nhiệt độ mục tiêu. Không di chuyển đầu phun.');
      return;
    }
    const hot =
      this.observedTemperature &&
      purgeAtTemperature(raw.nozzle_temper, this.state.temperature) &&
      snapshot.fieldFresh.nozzle_temper &&
      snapshot.fieldFresh.nozzle_target_temper;
    if (!hot) {
      if (status === 'awaiting_clear_heat') this.set('heating_clear');
      return;
    }
    if (this.clearMoveSent) return;
    this.clearMoveSent = true;
    try {
      this.checkIdle({ faults: false, clear: true });
      // The blob is already at the rear chute. Raise, travel to the front door, then sweep.
      await this.send('moving_clear', 'gcode_line', { param: doorSweep });
    } catch {
      this.interrupt('Đầu phun đã đủ nhiệt nhưng chưa di chuyển được. Kiểm tra máy đang rảnh.');
    }
  }

  async commandPurge(input) {
    const status = this.state.status;
    const invalid = () => new AppError('Thao tác không phù hợp với bước hiện tại.', 409);
    const ended =
      this.state.mode === 'retract' ? 'Đã kết thúc thao tác lùi sợi.' : 'Đã kết thúc thao tác đùn.';
    const startMode = startingModes.get(input.action);
    if (purgeModes.has(startMode)) {
      if (this.active) throw new AppError('Đang có một thao tác filament.', 409);
      const retract = startMode === 'retract';
      const { state, extruder } = this.checkIdle({ purge: true, allowStalledPullback: !retract });
      if (retract && !extruder.loaded)
        throw new AppError('Đầu đùn phải còn kẹp sợi trước khi lùi.', 409);
      if (!temperature(input.temperature)) throw new AppError('Nhập nhiệt độ từ 170 đến 300 °C.');
      if (
        !state.fieldFresh.nozzle_target_temper ||
        !Number.isInteger(state.nozzle.target) ||
        state.nozzle.target < 0 ||
        state.nozzle.target > 300
      )
        throw new AppError('Chưa đọc được nhiệt độ mục tiêu trước khi đùn.', 409);
      this.state = { id: randomUUID(), mode: startMode, temperature: input.temperature };
      this.previousPurgeTarget = state.nozzle.target;
      this.purgeHeatSeen = false;
      this.purgeContextLost = false;
      this.purgeJob =
        state.status === 'PAUSE' ? { file: state.activeFile, id: this.purgeJobId() } : null;
      await this.heat('awaiting_purge_heat', input.temperature);
      if (this.state.status === 'awaiting_purge_heat') void this.printer.pushall().catch(() => {});
    } else {
      if (!this.active || input.id !== this.state.id) throw invalid();
      if (input.action === 'cancel' && status === 'uncertain') {
        const current = this.printer.snapshot();
        if (
          this.samePurgeContext(current) &&
          !(
            current.fieldFresh.nozzle_target_temper &&
            current.nozzle.target === this.previousPurgeTarget
          )
        ) {
          const { state } = this.checkIdle({ purge: true, faults: false });
          await this.restorePurge(state, 'cancelled', ended);
        } else {
          this.set(
            'cancelled',
            this.samePurgeContext(current)
              ? ended
              : 'Trạng thái bản in đã thay đổi. P2S đang quản lý nhiệt độ mục tiêu.',
          );
        }
      } else if (input.action === 'cancel' && !motion.has(status) && status !== 'restoring_purge') {
        if (this.samePurgeContext(this.printer.snapshot())) {
          const { state } = this.checkIdle({ purge: true, faults: false });
          await this.restorePurge(state, 'cancelled', ended);
        } else {
          this.set(
            'cancelled',
            'Trạng thái bản in đã thay đổi. P2S đang quản lý nhiệt độ mục tiêu.',
          );
        }
      } else if (input.action === 'pushPurge' || input.action === 'retractPurge') {
        const retract = input.action === 'retractPurge';
        if (this.state.mode === 'retract' && !retract) throw invalid();
        if (status === 'awaiting_purge_heat' || status === 'heating_purge')
          throw new AppError('Đầu phun chưa đủ nhiệt.', 409);
        if (status !== 'ready_purge') throw invalid();
        const { state, extruder } = this.checkIdle({ purge: true, allowStalledPullback: !retract });
        if (!this.samePurgeContext(state)) throw invalid();
        if (retract && !extruder.loaded)
          throw new AppError('Đầu đùn phải còn kẹp sợi trước khi lùi.', 409);
        if (
          !state.fieldFresh.nozzle_temper ||
          !state.fieldFresh.nozzle_target_temper ||
          state.nozzle.target !== this.state.temperature ||
          !purgeAtTemperature(state.nozzle.current, this.state.temperature)
        )
          throw new AppError('Đầu phun chưa đủ nhiệt hoặc nhiệt độ đã thay đổi.', 409);
        await this.send(retract ? 'retracting_purge' : 'pushing_purge', 'set_extrusion_length', {
          extruder_index: 0,
          length: retract ? -10 : 10,
        });
      } else {
        throw invalid();
      }
    }
    return this.snapshot();
  }

  purgeJobId() {
    const report = this.printer.raw.print;
    return report?.subtask_id ?? report?.task_id ?? report?.job_id ?? null;
  }

  samePurgeContext(state) {
    if (this.purgeContextLost) return false;
    if (!this.purgeJob) return resting.has(state.status);
    return (
      state.status === 'PAUSE' &&
      state.activeFile === this.purgeJob.file &&
      this.purgeJobId() === this.purgeJob.id
    );
  }

  async restorePurge(state, status, message) {
    if (!this.samePurgeContext(state)) throw new AppError('Trạng thái bản in đã thay đổi.', 409);
    if (!state.fieldFresh.nozzle_target_temper)
      throw new AppError('Chưa đọc được nhiệt độ mục tiêu hiện tại.', 409);
    const target = this.state.temperature;
    const previous = this.previousPurgeTarget;
    const heatPending = !this.purgeHeatSeen && state.nozzle.target === previous;
    if (previous === target || (state.nozzle.target !== target && !heatPending)) {
      this.set(status, message);
      return;
    }
    this.purgeAfterRestore = { status, message };
    this.purgeRestoreNeedsProof = heatPending;
    await this.heat('restoring_purge', previous);
  }

  async observePurge(delta, snapshot, extruder, rejected, newExtruder) {
    const status = this.state.status;
    const raw = this.printer.raw.print;
    const retracting = status === 'retracting_purge';
    const allowStalledPullback = this.state.mode !== 'retract' && !retracting;
    if (delta.nozzle_target_temper === this.state.temperature) this.purgeHeatSeen = true;
    if (rejected && purgeMotion.has(status) && this.samePurgeContext(snapshot)) {
      try {
        const { state } = this.checkIdle({
          purge: true,
          faults: false,
          allowStalledPullback,
        });
        await this.restorePurge(
          state,
          'cancelled',
          `P2S từ chối ${retracting ? 'lùi sợi' : 'đùn'}. Kiểm tra thông báo trên máy.`,
        );
        return;
      } catch {
        // Report the failed command below if the target cannot be restored.
      }
    }
    if (!this.samePurgeContext(snapshot)) this.purgeContextLost = true;
    if (
      rejected ||
      !this.samePurgeContext(snapshot) ||
      (status !== 'restoring_purge' &&
        purgeFaults(snapshot, allowStalledPullback && pausedPullback(raw)))
    ) {
      this.interrupt(
        'P2S từ chối lệnh hoặc trạng thái máy đã thay đổi. Kiểm tra nhiệt độ và camera.',
      );
      return;
    }
    if (
      status === 'restoring_purge' &&
      delta.nozzle_target_temper === this.previousPurgeTarget &&
      (!this.purgeRestoreNeedsProof || this.purgeHeatSeen || this.accepted)
    ) {
      this.set(this.purgeAfterRestore.status, this.purgeAfterRestore.message);
    } else if (status === 'awaiting_purge_heat' || status === 'heating_purge') {
      if (Number.isFinite(delta.nozzle_temper)) this.observedTemperature = true;
      if (this.purgeHeatSeen && raw.nozzle_target_temper === this.state.temperature) {
        if (
          this.observedTemperature &&
          purgeAtTemperature(raw.nozzle_temper, this.state.temperature)
        )
          this.set('ready_purge');
        else if (status === 'awaiting_purge_heat') this.set('heating_purge');
      } else if (status === 'heating_purge') {
        this.interrupt('P2S đã thay đổi nhiệt độ mục tiêu. Kiểm tra trạng thái máy trước khi đùn.');
      }
    } else if (purgeMotion.has(status) && newExtruder && extruder) {
      if (extruder.direction === (retracting ? 2 : 1)) this.observedAction = true;
      if ((this.observedAction || this.accepted) && extruder.direction === 0) {
        try {
          const { state } = this.checkIdle({ purge: true, allowStalledPullback });
          await this.restorePurge(
            state,
            'completed',
            retracting
              ? 'Máy đã phản hồi lệnh lùi sợi 10 mm.'
              : 'Máy đã phản hồi lệnh đùn. Kiểm tra nhựa đã ra qua camera.',
          );
        } catch {
          this.interrupt(
            `Máy đã báo xong nhịp ${retracting ? 'lùi sợi' : 'đùn'}. Chưa xác nhận được khôi phục nhiệt độ.`,
          );
        }
      }
    }
  }

  async observeUnload(delta, snapshot, extruder, rejected, newExtruder, newExtruderState, newAms) {
    const status = this.state.status;
    const raw = this.printer.raw.print ?? {};
    const newFault =
      (Object.hasOwn(delta, 'print_error') || Object.hasOwn(delta, 'hms')) &&
      printerFaults(snapshot).some((fault) => fault.severity === 'error');
    if (rejected || newFault || (delta.gcode_state && !resting.has(delta.gcode_state))) {
      this.interrupt(
        'Máy báo lỗi, từ chối lệnh hoặc bắt đầu tác vụ khác. Kiểm tra trực tiếp trên P2S.',
      );
      return;
    }
    if (status === 'cooling' && delta.nozzle_target_temper === 0) {
      this.set(this.afterCooling, this.coolingMessage);
      return;
    }
    if (status === 'heating_unload') {
      if (Number.isFinite(delta.nozzle_temper)) this.observedTemperature = true;
      if (
        this.observedTemperature &&
        raw.nozzle_target_temper === this.state.temperature &&
        Math.abs(raw.nozzle_temper - this.state.temperature) <= 3
      )
        this.set('ready_unload');
      return;
    }
    if (status !== 'unloading_spool' || !(newExtruder || newExtruderState || newAms)) return;
    const amsState = raw.ams_status >> 8;
    this.observedSource ||= newExtruder;
    this.observedAms ||= newAms;
    if ((newExtruderState && extruder?.busy) || (newAms && amsState === 1))
      this.observedAction = true;
    if (
      !this.observedAction ||
      !this.observedSource ||
      !this.observedAms ||
      !this.telemetryFresh(snapshot) ||
      !extruder ||
      extruder.busy ||
      ![0, 3].includes(amsState) ||
      extruder.loaded ||
      extruder.source
    )
      return;
    try {
      this.checkIdle({ faults: false });
      await this.cool('completed', 'Đã rút sợi. Có thể tháo cuộn.');
    } catch {
      this.interrupt('Sợi đã rút khỏi đầu phun. Chưa tắt được gia nhiệt. Kiểm tra P2S.');
    }
  }

  async observe(report) {
    const delta = report.print;
    if (!delta) return;
    const raw = this.printer.raw.print ?? {};
    const extruder = readExtruder(raw.device);
    const status = this.state.status;
    if (!this.active || status === 'uncertain') return;
    const snapshot = this.printer.snapshot();
    const newExtruder =
      Array.isArray(delta.device?.extruder?.info) && snapshot.fieldFresh.extruder_info;
    const newExtruderState =
      Number.isInteger(delta.device?.extruder?.state) && snapshot.fieldFresh.extruder_state;
    const newAms = Number.isInteger(delta.ams_status) && snapshot.fieldFresh.ams_status;
    const matchingReply =
      this.packet &&
      delta.command === this.packet.command &&
      String(delta.sequence_id) === this.packet.sequence_id;
    if (matchingReply && (['success', 'ok'].includes(delta.result) || delta.errno === 0))
      this.accepted = true;
    const rejected =
      matchingReply && (['fail', 'failed'].includes(delta.result) || delta.errno < 0);
    if (purgeModes.has(this.state.mode))
      return this.observePurge(delta, snapshot, extruder, rejected, newExtruder);
    if (this.state.mode === 'clear') return this.observeClear(delta, snapshot, rejected);
    if (this.state.mode === 'unload')
      return this.observeUnload(
        delta,
        snapshot,
        extruder,
        rejected,
        newExtruder,
        newExtruderState,
        newAms,
      );
    const newFault =
      (Object.hasOwn(delta, 'print_error') || Object.hasOwn(delta, 'hms')) &&
      printerFaults(snapshot).some((fault) => fault.severity === 'error');
    if (rejected || newFault || (delta.gcode_state && !resting.has(delta.gcode_state))) {
      this.interrupt(
        'Máy báo lỗi, từ chối lệnh hoặc bắt đầu tác vụ khác. Kiểm tra trực tiếp trên P2S.',
      );
      return;
    }
    if (status === 'cooling' && delta.nozzle_target_temper === 0) {
      this.set(this.afterCooling, this.coolingMessage);
    } else if (['heating_old', 'heating_new'].includes(status)) {
      if (Number.isFinite(delta.nozzle_temper)) this.observedTemperature = true;
      const old = status === 'heating_old';
      const target = old ? this.state.oldTemp : this.state.newTemp;
      if (
        this.observedTemperature &&
        raw.nozzle_target_temper === target &&
        Math.abs(raw.nozzle_temper - target) <= 3
      )
        this.set(old ? 'ready_old' : 'ready_new');
    } else if (['pushing_old', 'pushing_new'].includes(status) && newExtruder && extruder) {
      if (extruder.direction === 1) this.observedAction = true;
      if ((this.observedAction || this.accepted) && extruder.direction === 0)
        this.set(status === 'pushing_old' ? 'verify_old' : 'verify_new');
    } else if (
      ['unloading', 'loading'].includes(status) &&
      (newExtruder || newExtruderState || newAms)
    ) {
      const amsState = raw.ams_status >> 8;
      this.observedSource ||= newExtruder;
      this.observedAms ||= newAms;
      if ((newExtruderState && extruder?.busy) || (newAms && amsState === 1))
        this.observedAction = true;
      if (
        !this.observedAction ||
        !this.observedSource ||
        !this.observedAms ||
        !this.telemetryFresh(snapshot) ||
        !extruder ||
        extruder.busy ||
        ![0, 3].includes(amsState)
      )
        return;
      if (status === 'loading' && this.newFilamentLoaded(extruder)) {
        this.set('verify_new');
      } else if (status === 'unloading' && !extruder.loaded && !extruder.source) {
        if (this.state.source === 'external') {
          this.set('waiting_external');
        } else if (this.state.source === this.oldSource) {
          this.set('waiting_ams_swap');
        } else {
          try {
            this.checkIdle();
            resolveTarget(this.state.source, raw);
            await this.load();
          } catch {
            this.interrupt('Sợi cũ đã rút. Chưa xác nhận nạp được sợi mới. Kiểm tra P2S.');
          }
        }
      }
    }
  }
}
