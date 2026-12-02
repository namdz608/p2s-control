import { rm } from 'node:fs/promises';
import { promisify } from 'node:util';
import { gunzip } from 'node:zlib';
import { AppError } from '../errors/app-error.mjs';

const decompressPreview = promisify(gunzip);

export class ProjectController {
  constructor(projects) {
    this.projects = projects;
  }

  index = async (_req, res) => {
    res.json(await this.projects.list());
  };

  folders = async (_req, res) => {
    res.json(await this.projects.listFolders());
  };

  createFolder = async (req, res) => {
    res.status(201).json(await this.projects.createFolder(req.body));
  };

  move = async (req, res) => {
    res.json(await this.projects.move(req.params.id, req.body));
  };

  preview = async (req, res) => {
    const image = await this.projects.preview(req.params.id, req.query.plate);
    res.setHeader('Content-Type', image.type);
    res.setHeader('Cache-Control', 'private, max-age=86400');
    res.setHeader('Content-Disposition', 'inline');
    res.send(image.body);
  };

  previewModel = async (req, res) => {
    const controller = new AbortController();
    const cancel = () => controller.abort();
    res.once('close', cancel);
    try {
      const preview = await this.projects.previewModel(
        req.params.id,
        req.query.plate,
        controller.signal,
      );
      const acceptsGzip = Boolean(req.acceptsEncodings('gzip'));
      const body = acceptsGzip ? preview : await decompressPreview(preview);
      if (controller.signal.aborted) return;
      res.vary('Accept-Encoding').type('json');
      if (acceptsGzip) res.setHeader('Content-Encoding', 'gzip');
      res.send(body);
    } catch (error) {
      if (!controller.signal.aborted) throw error;
    } finally {
      res.off('close', cancel);
    }
  };

  download = async (req, res, next) => {
    const file = await this.projects.download(req.params.id);
    res.download(file.path, file.name, (error) => {
      if (error && !res.destroyed) next(error);
    });
  };

  store = async (req, res) => {
    if (!req.file) throw new AppError('Chưa chọn tệp in.');
    try {
      res.status(201).json(await this.projects.add(req.file, req.body?.folderId));
    } finally {
      await rm(req.file.path, { force: true });
    }
  };

  destroy = async (req, res) => {
    const result = await this.projects.remove(req.params.id);
    res.json(result?.ok ? result : { ok: true });
  };

  queueStatus = (_req, res) => {
    res.json(this.projects.queue.snapshot());
  };

  startQueue = async (req, res) => {
    res.status(202).json(await this.projects.queue.start(req.body));
  };

  cancelQueue = (_req, res) => {
    res.json(this.projects.queue.cancel());
  };

  start = async (req, res) => {
    await this.projects.start(req.params.id, req.body);
    res.status(202).json({ ok: true, message: 'Đã gửi tác vụ. Chờ máy in xác nhận.' });
  };
}
