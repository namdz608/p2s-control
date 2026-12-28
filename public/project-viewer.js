import {
  AmbientLight,
  Box3,
  BufferGeometry,
  Color,
  DirectionalLight,
  DoubleSide,
  Float32BufferAttribute,
  MathUtils,
  Mesh,
  MeshLambertMaterial,
  OrthographicCamera,
  Scene,
  Sphere,
  Vector3,
  WebGLRenderer,
} from '/vendor/three.module.js';

function canvasRenderer(canvas) {
  const context = canvas.getContext('2d', { alpha: false });
  if (!context) throw new Error('Trình duyệt không hỗ trợ hiển thị 3D.');
  let pixelRatio = 1;
  let meshes;
  let faces;
  const point = new Vector3();
  return {
    setPixelRatio(ratio) {
      pixelRatio = Math.min(ratio, 1.5);
    },
    setSize(width, height) {
      canvas.width = Math.round(width * pixelRatio);
      canvas.height = Math.round(height * pixelRatio);
    },
    render(scene, camera) {
      if (!meshes) {
        meshes = [];
        faces = [];
        scene.traverse((object) => {
          if (!object.isMesh) return;
          const positions = object.geometry.attributes.position;
          const indices = object.geometry.index.array;
          const vertices = new Float32Array(positions.count * 3);
          const projected = new Float32Array(vertices.length);
          const color = object.material.color.getHex();
          const channels = [color >> 16, (color >> 8) & 255, color & 255];
          const palette = Array.from(
            { length: 65 },
            (_, index) =>
              `rgb(${channels.map((value) => Math.min(255, Math.round(value * (0.5 + index / 112)))).join(',')})`,
          );
          const mesh = { vertices, projected, palette };
          for (let i = 0; i < positions.count; i++) {
            point.fromBufferAttribute(positions, i).applyMatrix4(object.matrixWorld);
            vertices.set([point.x, point.y, point.z], i * 3);
          }
          for (let i = 0; i < indices.length; i += 3) {
            faces.push({
              mesh,
              a: indices[i] * 3,
              b: indices[i + 1] * 3,
              c: indices[i + 2] * 3,
              depth: 0,
              shade: 0,
            });
          }
          meshes.push(mesh);
        });
      }
      camera.updateMatrixWorld();
      const width = canvas.width;
      const height = canvas.height;
      const depthScale = ((camera.far - camera.near) * height) / (2 * (camera.top - camera.bottom));
      for (const { vertices, projected } of meshes) {
        for (let i = 0; i < vertices.length; i += 3) {
          point.fromArray(vertices, i).project(camera);
          projected[i] = (point.x + 1) * width * 0.5;
          projected[i + 1] = (1 - point.y) * height * 0.5;
          projected[i + 2] = point.z * depthScale;
        }
      }
      const visible = [];
      for (const face of faces) {
        const {
          mesh: { projected: p },
          a,
          b,
          c,
        } = face;
        if (
          Math.min(p[a], p[b], p[c]) > width ||
          Math.max(p[a], p[b], p[c]) < 0 ||
          Math.min(p[a + 1], p[b + 1], p[c + 1]) > height ||
          Math.max(p[a + 1], p[b + 1], p[c + 1]) < 0
        )
          continue;
        const ax = p[b] - p[a],
          ay = p[a + 1] - p[b + 1],
          az = p[b + 2] - p[a + 2];
        const bx = p[c] - p[a],
          by = p[a + 1] - p[c + 1],
          bz = p[c + 2] - p[a + 2];
        const nz = ax * by - ay * bx;
        if (nz <= 0) continue;
        const nx = ay * bz - az * by,
          ny = az * bx - ax * bz;
        const magnitude = Math.hypot(nx, ny, nz);
        face.depth = p[a + 2] + p[b + 2] + p[c + 2];
        face.shade = Math.round(
          64 * MathUtils.clamp((-0.36 * nx + 0.42 * ny + 0.83 * nz) / magnitude, 0, 1),
        );
        visible.push(face);
      }
      visible.sort((a, b) => b.depth - a.depth);
      context.fillStyle = '#141a20';
      context.fillRect(0, 0, width, height);
      context.lineWidth = 0.7;
      context.lineJoin = 'round';
      for (const {
        mesh: { projected: p, palette },
        a,
        b,
        c,
        shade,
      } of visible) {
        context.beginPath();
        context.moveTo(p[a], p[a + 1]);
        context.lineTo(p[b], p[b + 1]);
        context.lineTo(p[c], p[c + 1]);
        context.closePath();
        context.fillStyle = palette[shade];
        context.strokeStyle = palette[shade];
        context.fill();
        context.stroke();
      }
    },
    dispose() {
      meshes = undefined;
      faces = undefined;
    },
  };
}

function createRenderer() {
  const canvas = document.createElement('canvas');
  try {
    const context = canvas.getContext('webgl2', { antialias: true });
    if (context) {
      canvas.dataset.renderer = 'webgl';
      return { canvas, renderer: new WebGLRenderer({ canvas, context }) };
    }
  } catch {
    // Keep rotation available if WebGL is disabled or cannot initialize.
  }
  const fallback = document.createElement('canvas');
  fallback.dataset.renderer = 'canvas';
  return { canvas: fallback, renderer: canvasRenderer(fallback) };
}

export function createProjectViewer(container, model, controls, options = {}) {
  const { canvas, renderer } = createRenderer();
  canvas.tabIndex = 0;
  canvas.setAttribute(
    'aria-label',
    options.assembly ? 'Mô hình 3D đã lắp ráp' : 'Mô hình 3D của plate',
  );
  canvas.setAttribute('aria-describedby', 'model-help');
  renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
  const scene = new Scene();
  scene.background = new Color('#141a20');
  // Lambert divides diffuse by π. Ambient keeps the filament hue; the key
  // follows the camera so creases stay visible on the side being viewed.
  const key = new DirectionalLight(0xffffff, Math.PI * 0.55);
  const fill = new DirectionalLight(0xffffff, Math.PI * 0.15);
  scene.add(key, fill, key.target, fill.target, new AmbientLight(0xffffff, Math.PI * 0.45));

  const materials = new Map();
  const geometries = model.meshes.map(({ positions, indices }) => {
    const geometry = new BufferGeometry();
    geometry.setAttribute('position', new Float32BufferAttribute(positions, 3));
    geometry.setIndex(indices);
    return geometry;
  });
  for (const [index, { mesh, matrix, color = '#8db8ce' }] of model.instances.entries()) {
    // The per-file contrast setting distinguishes details that use the same filament as the body.
    const shade =
      index === 0 && Number.isFinite(options.bodyShade)
        ? MathUtils.clamp(options.bodyShade, 0.5, 1)
        : 1;
    const materialKey = `${color}:${shade}`;
    if (!materials.has(materialKey)) {
      // Pure black matches the stage and disappears. A dark charcoal stays readable.
      const displayColor = new Color(color === '#000000' ? '#3a4148' : color);
      if (shade < 1) displayColor.convertLinearToSRGB().multiplyScalar(shade).convertSRGBToLinear();
      materials.set(
        materialKey,
        new MeshLambertMaterial({ color: displayColor, side: DoubleSide, flatShading: true }),
      );
    }
    const part = new Mesh(geometries[mesh], materials.get(materialKey));
    part.matrixAutoUpdate = false;
    const [a, b, c, d, e, f, g, h, i, x, y, z] = matrix;
    part.matrix.set(a, d, g, x, b, e, h, y, c, f, i, z, 0, 0, 0, 1);
    scene.add(part);
  }

  scene.updateMatrixWorld(true);
  const bounds = new Box3().setFromObject(scene);
  const { center, radius } = bounds.getBoundingSphere(new Sphere());
  const half = bounds.getSize(new Vector3()).multiplyScalar(0.5);
  const size = Math.max(radius, 0.01);
  const radial = Math.hypot(half.x, half.y);
  const target = new Vector3();
  const camera = new OrthographicCamera(-1, 1, 1, -1, size / 400, size * 8);
  camera.up.set(0, 0, 1);
  const frontAzimuth = MathUtils.degToRad(
    Number.isFinite(options.frontAngle) ? options.frontAngle : -90,
  );
  const frontElevation = MathUtils.degToRad(
    Number.isFinite(options.tilt) ? MathUtils.clamp(options.tilt, -80, 80) : 15,
  );
  let azimuth = frontAzimuth + (options.view === 'rear' ? Math.PI : 0);
  let elevation = frontElevation;
  let zoom = 1;
  let closeup = Boolean(options.closeup);
  let aspect = 1;
  let frame = 0;
  let pointer;

  function render() {
    frame = 0;
    target.copy(center);
    if (closeup) target.z += half.z * 0.52;
    const vertical = half.z * Math.cos(elevation) + radial * Math.abs(Math.sin(elevation));
    const extent = Math.max(vertical, radial / aspect, 0.01) * 1.12 * zoom * (closeup ? 0.61 : 1);
    camera.left = -extent * aspect;
    camera.right = extent * aspect;
    camera.top = extent;
    camera.bottom = -extent;
    camera.updateProjectionMatrix();
    const distance = size * 3;
    const plane = distance * Math.cos(elevation);
    camera.position.set(
      target.x + plane * Math.cos(azimuth),
      target.y + plane * Math.sin(azimuth),
      target.z + distance * Math.sin(elevation),
    );
    camera.lookAt(target);
    key.position.copy(camera.position);
    key.target.position.copy(target);
    fill.position.set(
      target.x - (camera.position.y - target.y),
      target.y + (camera.position.x - target.x),
      camera.position.z,
    );
    fill.target.position.copy(target);
    renderer.render(scene, camera);
  }

  function update() {
    const angle = MathUtils.euclideanModulo(
      Math.round(MathUtils.radToDeg(azimuth - frontAzimuth)),
      360,
    );
    controls.angle.value = angle;
    controls.angle.setAttribute('aria-valuetext', `${angle} độ`);
    controls.front.setAttribute('aria-pressed', String(angle === 0));
    controls.rear.setAttribute('aria-pressed', String(angle === 180));
    controls.closeup.setAttribute('aria-pressed', String(closeup));
    controls.closeup.textContent = closeup ? 'Toàn thân' : 'Cận cảnh';
    if (!frame) frame = requestAnimationFrame(render);
  }

  function resize() {
    const { clientWidth, clientHeight } = container;
    if (!clientWidth || !clientHeight) return;
    aspect = clientWidth / clientHeight;
    renderer.setSize(clientWidth, clientHeight, false);
    update();
  }

  function rotate(x, y) {
    azimuth -= x * 0.008;
    elevation = MathUtils.clamp(elevation + y * 0.008, -1.55, 1.55);
    update();
  }

  function magnify(direction) {
    zoom = MathUtils.clamp(zoom * Math.pow(1.12, direction), 0.3, 5);
    update();
  }

  function setAngle(angle) {
    azimuth = frontAzimuth + MathUtils.degToRad(angle);
    update();
  }

  const events = new AbortController();
  const listener = { signal: events.signal };
  canvas.addEventListener(
    'pointerdown',
    (event) => {
      if (event.button !== 0 || pointer) return;
      pointer = { id: event.pointerId, x: event.clientX, y: event.clientY };
      canvas.setPointerCapture(pointer.id);
    },
    listener,
  );
  canvas.addEventListener(
    'pointermove',
    (event) => {
      if (pointer?.id !== event.pointerId) return;
      rotate(event.clientX - pointer.x, event.clientY - pointer.y);
      pointer.x = event.clientX;
      pointer.y = event.clientY;
    },
    listener,
  );
  canvas.addEventListener(
    'lostpointercapture',
    () => {
      pointer = undefined;
    },
    listener,
  );
  canvas.addEventListener(
    'wheel',
    (event) => {
      event.preventDefault();
      magnify(Math.sign(event.deltaY));
    },
    { ...listener, passive: false },
  );
  canvas.addEventListener(
    'keydown',
    (event) => {
      switch (event.key) {
        case 'ArrowLeft':
          rotate(-20, 0);
          break;
        case 'ArrowRight':
          rotate(20, 0);
          break;
        case 'ArrowUp':
          rotate(0, -20);
          break;
        case 'ArrowDown':
          rotate(0, 20);
          break;
        case '+':
        case '=':
          magnify(-1);
          break;
        case '-':
          magnify(1);
          break;
        default:
          return;
      }
      event.preventDefault();
    },
    listener,
  );
  controls.front.addEventListener('click', () => setAngle(0), listener);
  controls.rear.addEventListener('click', () => setAngle(180), listener);
  controls.angle.addEventListener('input', () => setAngle(Number(controls.angle.value)), listener);
  controls.closeup.addEventListener(
    'click',
    () => {
      closeup = !closeup;
      zoom = 1;
      update();
    },
    listener,
  );
  controls.reset.addEventListener(
    'click',
    () => {
      azimuth = frontAzimuth;
      elevation = frontElevation;
      zoom = 1;
      closeup = false;
      update();
    },
    listener,
  );

  container.append(canvas);
  const observer = new ResizeObserver(resize);
  observer.observe(container);
  resize();
  return () => {
    events.abort();
    observer.disconnect();
    cancelAnimationFrame(frame);
    for (const geometry of geometries) geometry.dispose();
    for (const material of materials.values()) material.dispose();
    renderer.dispose();
    canvas.remove();
  };
}
