import { PrintQueueService } from './print-queue.service.mjs';
import { randomBytes } from 'node:crypto';
import { promisify } from 'node:util';
import { gzip } from 'node:zlib';
import { AppError } from '../errors/app-error.mjs';
import { ProjectModel } from '../models/project.model.mjs';
import { ProjectFolderModel } from '../models/project-folder.model.mjs';
import { inspectArchive, readPlatePreview } from './project-archive.service.mjs';
import { assemblyUnavailable, readPlateModel } from './project-model-preview.service.mjs';
import { disablePrimeLine } from './project-prime-line.service.mjs';
import { buildPrintRequest } from './print-request.service.mjs';
import { uploadPrinterFile } from './printer-file.service.mjs';

const gzipPreview = promisify(gzip);
const maxPreviewCacheBytes = 32 * 1024 ** 2;

function getPlateNumber(project, plate) {
  if (typeof plate === 'string' && /^[1-9]\d{0,2}$/.test(plate)) {
    const number = Number(plate);
    if (project.plates.some((item) => item.number === number)) return number;
  }
  throw new AppError('Plate không có trong tệp in.', 404);
}

export class ProjectService {
  static async open(directory, printer, config, upload = uploadPrinterFile) {
    const model = await ProjectModel.open(directory);
    const folders = await ProjectFolderModel.open(directory);
    return new ProjectService(model, printer, config, upload, folders);
  }

  constructor(model, printer, config, upload = uploadPrinterFile, folders) {
    this.model = model;
    this.folders = folders;
    this.printer = printer;
    this.config = config;
    this.upload = upload;
    this.storage = null;
    this.queue = new PrintQueueService(this);
    this.previewTail = Promise.resolve();
    this.previewCache = new Map();
    this.previewCacheBytes = 0;
  }

  list() {
    return this.model.list();
  }

  listFolders() {
    return this.folders.list();
  }

  createFolder(input) {
    const name = typeof input?.name === 'string' ? input.name.trim().normalize('NFC') : '';
    if (
      !name ||
      name.length > 80 ||
      /[\u0000-\u001f\u007f/\\]/.test(name) ||
      ['.', '..'].includes(name)
    )
      throw new AppError(
        'Tên thư mục phải có 1–80 ký tự, không chứa dấu /, \\ hoặc ký tự điều khiển.',
      );
    if (input.parentId !== undefined && input.parentId !== null)
      throw new AppError('Chỉ hỗ trợ thư mục một cấp.');
    return this.folders.add(name);
  }

  async preview(id, plate) {
    const project = await this.model.get(id);
    const plateNumber =
      plate === undefined || plate === '' ? undefined : getPlateNumber(project, plate);
    const image = await readPlatePreview(this.model.file(project.id, 'gcode.3mf'), plateNumber);
    if (!image) throw new AppError('Tệp không có ảnh xem trước.', 404);
    return image;
  }

  async previewModel(id, plate, signal) {
    const project = await this.model.get(id);
    const assembly = plate === 'assembly';
    if (assembly && project.plates.length < 2) throw assemblyUnavailable();
    const target = assembly ? plate : getPlateNumber(project, plate);
    const key = `${id}:${target}`;
    const cached = this.cachedPreview(key);
    if (cached) return cached;
    const preview = this.previewTail.then(async () => {
      signal?.throwIfAborted();
      const cached = this.cachedPreview(key);
      if (cached) return cached;
      const plates = assembly
        ? project.plates
        : project.plates.filter(({ number }) => number === target);
      const model = await readPlateModel(this.model.file(id, 'gcode.3mf'), target, {
        onlyPlate: project.plates.length === 1,
        signal,
        filaments: plates.flatMap(({ filaments }) => filaments ?? []),
      });
      const compressed = await gzipPreview(JSON.stringify(model), { level: 1 });
      await this.model.get(id);
      if (compressed.length <= maxPreviewCacheBytes) {
        while (this.previewCacheBytes + compressed.length > maxPreviewCacheBytes) {
          this.deleteCachedPreview(this.previewCache.keys().next().value);
        }
        this.previewCache.set(key, compressed);
        this.previewCacheBytes += compressed.length;
      }
      return compressed;
    });
    this.previewTail = preview.then(
      () => {},
      () => {},
    );
    return preview;
  }

  cachedPreview(key) {
    const cached = this.previewCache.get(key);
    if (cached) {
      this.previewCache.delete(key);
      this.previewCache.set(key, cached);
    }
    return cached;
  }

  deleteCachedPreview(key) {
    this.previewCacheBytes -= this.previewCache.get(key).length;
    this.previewCache.delete(key);
  }

  async download(id) {
    const project = await this.model.get(id);
    return {
      path: this.model.file(project.id, 'gcode.3mf'),
      name: `${project.name || project.id}.gcode.3mf`,
    };
  }

  async validateFolder(folderId) {
    if (folderId === null || folderId === undefined || folderId === '') return null;
    await this.folders.get(folderId);
    return folderId;
  }

  async move(id, input) {
    if (!input || !Object.hasOwn(input, 'folderId')) throw new AppError('Chưa chọn thư mục đích.');
    const folderId = await this.validateFolder(input.folderId);
    return this.model.move(id, folderId);
  }

  async add(file, destination) {
    const folderId = await this.validateFolder(destination);
    const details = await inspectArchive(file.path);
    await disablePrimeLine(file.path);
    return this.model.add(file, { ...details, folderId });
  }

  async remove(id) {
    if (this.queue.active) throw new AppError('Đợi hoặc hủy hàng đợi trước khi xóa tệp.', 409);
    if (this.printer.jobPending) throw new AppError('Đang gửi tệp in. Đợi tác vụ hoàn tất.', 409);
    await this.model.get(id);
    let usb = 'skipped';
    if (this.storage) {
      const copy = await this.storage.removeOwnedCopy(id);
      usb = copy.reason;
    }
    await this.model.remove(id);
    for (const key of this.previewCache.keys()) {
      if (key.startsWith(`${id}:`)) this.deleteCachedPreview(key);
    }
    return { ok: true, usb };
  }

  async start(id, input, queueToken) {
    if (this.printer.filamentChange?.active)
      throw new AppError('Đợi đổi filament kết thúc trước khi bắt đầu in.', 409);
    if (this.printer.maintenance?.active)
      throw new AppError(
        'Đang hiệu chuẩn hoặc chưa rõ kết quả hiệu chuẩn. Kiểm tra máy trước khi in.',
        409,
      );
    if (this.queue.active && queueToken !== this.queue.token)
      throw new AppError('Hàng đợi đang chạy. Đợi hoặc hủy hàng đợi trước khi in riêng.', 409);
    if (this.printer.jobPending || this.printer.configPending)
      throw new AppError('Đang gửi tác vụ in hoặc đổi kết nối. Vui lòng đợi.', 409);
    this.printer.jobPending = true;
    let submitted = false;
    try {
      this.printer.assertReady();
      const project = await this.model.get(id);
      const payload = buildPrintRequest(project, input, this.printer.snapshot());
      this.printer.event('Đang gửi tệp tới thẻ nhớ máy in…');
      try {
        await this.upload(this.config.get(), this.model.file(id, 'gcode.3mf'), `${id}.gcode.3mf`);
      } catch {
        throw new AppError(
          'Không gửi được tệp qua FTPS cổng 990. Kiểm tra Developer Mode, thẻ nhớ và kết nối.',
          502,
        );
      }
      if (queueToken && (!this.queue.active || queueToken !== this.queue.token))
        throw new AppError('Hàng đợi đã bị hủy.', 409);
      this.printer.assertReady();
      buildPrintRequest(project, input, this.printer.snapshot());
      payload.print.sequence_id = randomBytes(4).readUInt32BE().toString();
      this.printer.holdSubmission();
      await this.printer.publish(payload);
      submitted = true;
      this.printer.event('Đã gửi tác vụ in. Chờ máy in xác nhận và cập nhật tiến độ.');
    } finally {
      if (!submitted) {
        this.printer.cancelSubmission?.();
        this.printer.jobPending = false;
      }
    }
  }
}
