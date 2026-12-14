import { PerspectiveCamera, Vector3 } from "three";
import { LENGTH } from "./shaders.ts";

type Three = [number, number, number];
/**
 * Where the camera is at a place of the story. `shift` moves the picture to the side of the text, as a share of half the
 * screen: first on a wide screen, and then on a narrow one. On a narrow one the camera is also `back` times as far away.
 */
type Key = { at: number; eye: Three; target: Three; angle: number; shift: [number, number]; narrow: [number, number]; back: number };

const near = LENGTH / 2;
const KEYS: Key[] = [
  // The planet at night.
  { at: 0, eye: [0, 0.1, 3.5], target: [0, 0, 0], angle: 34, shift: [0.43, -0.2], narrow: [0.22, -0.68], back: 1.5 },
  { at: 0.3, eye: [0.05, 0.3, 3.1], target: [0.06, 0.1, 0], angle: 35, shift: [0.4, -0.16], narrow: [0.2, -0.4], back: 1.45 },
  // Low above the horizon.
  { at: 1, eye: [0.3, 1.03, 1.12], target: [0.55, 0.72, -0.2], angle: 46, shift: [0.2, -0.42], narrow: [0, 0.22], back: 1.12 },
  { at: 1.4, eye: [0.2, 1.1, 1.2], target: [0.5, 0.76, -0.2], angle: 46, shift: [0.2, -0.42], narrow: [0, 0.22], back: 1.12 },
  // Away from it, to see it open.
  { at: 1.72, eye: [-2.4, 1.35, 5], target: [0.4, -0.1, 0], angle: 42, shift: [0.1, -0.1], narrow: [0, 0.02], back: 1.55 },
  { at: 1.95, eye: [-6, 2.1, 9.5], target: [0.5, -0.5, 2], angle: 41, shift: [0.3, -0.2], narrow: [0, 0.04], back: 1.2 },
  // Over the near end of the strands.
  { at: 2.2, eye: [-6.6, 1.35, near + 2.6], target: [0, -0.75, near - 5], angle: 42, shift: [-0.12, -0.22], narrow: [0, 0.02], back: 1.12 },
  { at: 2.62, eye: [-5.6, 0.95, near + 1.8], target: [0.2, -0.75, near - 4.6], angle: 43, shift: [-0.14, -0.22], narrow: [0, 0.02], back: 1.12 },
  // Around the block.
  { at: 3, eye: [4.2, 2.8, 9], target: [0, 0, 0], angle: 35, shift: [0.46, 0.02], narrow: [0.03, 0.54], back: 1.85 },
  { at: 3.62, eye: [-3, 2.4, 9.2], target: [0, 0, 0], angle: 35, shift: [0.46, 0.02], narrow: [0.03, 0.54], back: 1.85 },
  // Closer, while the light looks for the answer.
  { at: 3.9, eye: [-2.4, 0.9, 5.6], target: [-1.75, 0, 0], angle: 36, shift: [0, -0.1], narrow: [0, -0.06], back: 1.5 },
  { at: 5, eye: [-1.7, 0.5, 6.4], target: [-1.75, 0.1, 0], angle: 36, shift: [0, 0.1], narrow: [0, 0], back: 1.5 },
  // In front of the star.
  { at: 6, eye: [0, 0.1, 8.4], target: [0, 0, 0], angle: 38, shift: [0, 0], narrow: [0, 0], back: 1.3 },
  { at: 7, eye: [0, 0, 7], target: [0, 0, 0], angle: 38, shift: [0, 0], narrow: [0, 0], back: 1.3 },
];

const eye = new Vector3(), target = new Vector3();

/** A smooth way through all the places, so that the camera never stops or turns suddenly. */
function between(read: (key: Key) => number, index: number, share: number): number {
  const key = (at: number) => KEYS[Math.min(Math.max(at, 0), KEYS.length - 1)]!;
  const [a, b, c, d] = [key(index - 1), key(index), key(index + 1), key(index + 2)];
  const width = c.at - b.at || 1;
  const slope = (from: Key, middle: Key, to: Key) => {
    const before = (read(middle) - read(from)) / (middle.at - from.at || 1), after = (read(to) - read(middle)) / (to.at - middle.at || 1);
    // At a turning point it stays, so it never goes further than a place.
    return before * after <= 0 ? 0 : (2 * before * after) / (before + after);
  };
  const s2 = share * share, s3 = s2 * share;
  return read(b) * (2 * s3 - 3 * s2 + 1) + read(c) * (3 * s2 - 2 * s3)
    + slope(a, b, c) * width * (s3 - 2 * s2 + share) + slope(b, c, d) * width * (s3 - s2);
}

export function placeCamera(camera: PerspectiveCamera, at: number, aspect: number, pointer: [number, number], lift: number) {
  let index = 0;
  while (index < KEYS.length - 2 && KEYS[index + 1]!.at <= at) index++;
  const a = KEYS[index]!, b = KEYS[index + 1]!;
  const share = Math.min(Math.max((at - a.at) / (b.at - a.at), 0), 1);
  const value = (read: (key: Key) => number) => between(read, index, share);
  // 0 on a wide screen and 1 on a phone.
  const narrow = Math.min(Math.max((1.25 - aspect) / 0.6, 0), 1);
  const back = 1 + (value((key) => key.back) - 1) * narrow;
  eye.set(value((key) => key.eye[0]), value((key) => key.eye[1]), value((key) => key.eye[2]));
  target.set(value((key) => key.target[0]), value((key) => key.target[1]), value((key) => key.target[2]));
  const far = eye.distanceTo(target);
  eye.sub(target).multiplyScalar(back);
  eye.x += pointer[0] * 0.05 * far;
  eye.y += pointer[1] * 0.035 * far;
  eye.add(target);
  camera.position.copy(eye);
  camera.lookAt(target);
  camera.fov = value((key) => key.angle);
  camera.aspect = aspect;
  camera.updateProjectionMatrix();
  camera.projectionMatrix.elements[8] = -(value((key) => key.shift[0]) * (1 - narrow) + value((key) => key.narrow[0]) * narrow);
  camera.projectionMatrix.elements[9] = -(value((key) => key.shift[1]) * (1 - narrow) + value((key) => key.narrow[1]) * narrow + lift);
  camera.projectionMatrixInverse.copy(camera.projectionMatrix).invert();
  camera.updateMatrixWorld();
}
