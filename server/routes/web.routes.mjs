import { Router } from 'express';
import { fileURLToPath } from 'node:url';
import { home } from '../controllers/web.controller.mjs';

export function webRoutes() {
  const router = Router();
  router.get('/', home);
  for (const asset of ['three.module.js', 'three.core.js']) {
    const file = fileURLToPath(new URL(`../../node_modules/three/build/${asset}`, import.meta.url));
    router.get(`/vendor/${asset}`, (_req, res) => {
      res.setHeader('Cache-Control', 'no-store');
      res.sendFile(file);
    });
  }
  return router;
}
