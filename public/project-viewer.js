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
  MeshStandardMaterial,
  PerspectiveCamera,
  Scene,
  Sphere,
  WebGLRenderer,
} from '/vendor/three.module.js';

export function createProjectViewer(container, model, resetButton) {
  const canvas = document.createElement('canvas');
  canvas.tabIndex = 0;
  canvas.setAttribute('aria-label', 'Mô hình 3D của plate');
  canvas.setAttribute('aria-describedby', 'model-help');
  const context = canvas.getContext('webgl2', { antialias: true });
  if (!context) throw new Error('Trình duyệt không hỗ trợ hiển thị 3D.');

  const renderer = new WebGLRenderer({ canvas, context });
  renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2));
  const scene = new Scene();
  scene.background = new Color('#141a20');
  // MeshStandardMaterial divides diffuse by π. Keep the viewed side near the
  // filament swatch: ambient holds the color in shadow, the key follows the camera.
  const key = new DirectionalLight(0xffffff, Math.PI * 0.32);
  const fill = new DirectionalLight(0xffffff, Math.PI * 0.1);
  scene.add(key, fill, key.target, fill.target, new AmbientLight(0xffffff, Math.PI * 0.62));

  const materials = new Map();
  const geometries = model.meshes.map(({ positions, indices }) => {
    const geometry = new BufferGeometry();
    geometry.setAttribute('position', new Float32BufferAttribute(positions, 3));
    geometry.setIndex(indices);
    geometry.computeVertexNormals();
    return geometry;
  });
  for (const { mesh, matrix, color = '#8db8ce' } of model.instances) {
    if (!materials.has(color)) {
      // Pure black matches the stage and disappears. A dark charcoal stays readable.
      const displayColor = color === '#000000' ? '#3a4148' : color;
      materials.set(
        color,
        new MeshStandardMaterial({
          color: displayColor,
          roughness: 1,
          metalness: 0,
          side: DoubleSide,
        }),
      );
    }
    const part = new Mesh(geometries[mesh], materials.get(color));
    part.matrixAutoUpdate = false;
    const [a, b, c, d, e, f, g, h, i, x, y, z] = matrix;
    part.matrix.set(a, d, g, x, b, e, h, y, c, f, i, z, 0, 0, 0, 1);
    scene.add(part);
  }

  scene.updateMatrixWorld(true);
  const { center, radius } = new Box3().setFromObject(scene).getBoundingSphere(new Sphere());
  const size = Math.max(radius, 0.01);
  const camera = new PerspectiveCamera(40, 1, size / 400, size * 240);
  camera.up.set(0, 0, 1);
  let azimuth = -Math.PI / 3;
  let elevation = Math.PI / 5;
  let zoom = 1;
  let pointer;

  function render() {
    const vertical = MathUtils.degToRad(camera.fov / 2);
    const horizontal = Math.atan(Math.tan(vertical) * camera.aspect);
    const distance = (1.12 * size * zoom) / Math.sin(Math.min(vertical, horizontal));
    const plane = distance * Math.cos(elevation);
    camera.position.set(
      center.x + plane * Math.cos(azimuth),
      center.y + plane * Math.sin(azimuth),
      center.z + distance * Math.sin(elevation),
    );
    camera.lookAt(center);
    key.position.copy(camera.position);
    key.target.position.copy(center);
    fill.position.set(
      center.x - (camera.position.y - center.y),
      center.y + (camera.position.x - center.x),
      camera.position.z,
    );
    fill.target.position.copy(center);
    renderer.render(scene, camera);
  }

  function resize() {
    const { clientWidth, clientHeight } = container;
    if (!clientWidth || !clientHeight) return;
    camera.aspect = clientWidth / clientHeight;
    camera.updateProjectionMatrix();
    renderer.setSize(clientWidth, clientHeight, false);
    render();
  }

  function rotate(x, y) {
    azimuth -= x * 0.008;
    elevation = MathUtils.clamp(elevation + y * 0.008, -1.55, 1.55);
    render();
  }

  function magnify(direction) {
    zoom = MathUtils.clamp(zoom * Math.pow(1.12, direction), 0.3, 5);
    render();
  }

  const events = new AbortController();
  const options = { signal: events.signal };
  canvas.addEventListener(
    'pointerdown',
    (event) => {
      if (event.button !== 0 || pointer) return;
      pointer = { id: event.pointerId, x: event.clientX, y: event.clientY };
      canvas.setPointerCapture(pointer.id);
    },
    options,
  );
  canvas.addEventListener(
    'pointermove',
    (event) => {
      if (pointer?.id !== event.pointerId) return;
      rotate(event.clientX - pointer.x, event.clientY - pointer.y);
      pointer.x = event.clientX;
      pointer.y = event.clientY;
    },
    options,
  );
  canvas.addEventListener(
    'lostpointercapture',
    () => {
      pointer = undefined;
    },
    options,
  );
  canvas.addEventListener(
    'wheel',
    (event) => {
      event.preventDefault();
      magnify(Math.sign(event.deltaY));
    },
    { ...options, passive: false },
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
    options,
  );
  resetButton.addEventListener(
    'click',
    () => {
      azimuth = -Math.PI / 3;
      elevation = Math.PI / 5;
      zoom = 1;
      render();
    },
    options,
  );

  container.append(canvas);
  const observer = new ResizeObserver(resize);
  observer.observe(container);
  resize();
  return () => {
    events.abort();
    observer.disconnect();
    for (const geometry of geometries) geometry.dispose();
    for (const material of materials.values()) material.dispose();
    renderer.dispose();
    canvas.remove();
  };
}
