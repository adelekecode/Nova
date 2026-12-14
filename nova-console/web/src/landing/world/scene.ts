import {
  BackSide, BufferAttribute, BufferGeometry, ColorManagement, CustomBlending, DoubleSide, Euler, LinearSRGBColorSpace, LineSegments, Matrix3,
  Matrix4, Mesh, OneFactor, OneMinusSrcAlphaFactor, PerspectiveCamera, PlaneGeometry, Points as PointCloud, Quaternion, Scene, ShaderMaterial, SphereGeometry, Vector3, Vector4,
  WebGLRenderer, type IUniform, type Material,
} from "three";
import landUrl from "../land.bin?url";
import type { LiveStar } from "../live-star.ts";
import { placeCamera } from "./camera.ts";
import { LABELLED, makePoints, makeRidges, makeTrails, STRANDS, valueOf, type Site } from "./points.ts";
import {
  airFragment, BLOCK, bodyFragment, bodyVertex, guidesVertex, HEIGHT, LENGTH, LINE, lineFragment, PAST, pointsFragment, pointsVertex, ridgesFragment, ridgesVertex, starFragment, starVertex,
  trailsVertex, WIDTH,
} from "./shaders.ts";

ColorManagement.enabled = false;

/** One turn of the planet, which is also the time that a strand shows. */
const TURN_MS = 120_000;
const SIZES = [16, 6.8, 4.1, 2.9] as const;

/** What the page knows and the scene shows. */
export type View = {
  /** The place in the story: the whole part is the chapter. From 6 on it is the end of the page. */
  place: number;
  /** The line of the chart, as shares of the screen, and how far the light has become this line. */
  chart: { left: number; top: number; right: number; bottom: number; heights: number[]; color: [number, number, number] } | null;
  landed: number;
  /** How many pixels higher everything is. */
  lift: number;
};
export type Label = { element: HTMLElement; value: HTMLElement };
type Parts = { canvas: HTMLCanvasElement; labels: Label[]; ticks: HTMLElement[]; onStep: (step: number) => void };

const smooth = (from: number, to: number, value: number) => {
  const share = Math.min(Math.max((value - from) / (to - from), 0), 1);
  return share * share * (3 - 2 * share);
};
const mix = (a: number, b: number, share: number) => a + (b - a) * share;
const tickNames = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", second: "2-digit" });

export async function loadLand(signal: AbortSignal): Promise<Uint8Array> {
  const answer = await fetch(landUrl, { signal });
  if (!answer.ok) throw new Error("The map of the land is missing.");
  return new Uint8Array(await answer.arrayBuffer());
}

export class World {
  private readonly renderer: WebGLRenderer;
  private readonly scene = new Scene();
  private readonly camera = new PerspectiveCamera(35, 1, 0.02, 80);
  private readonly uniforms = {
    uTime: { value: 0 }, uFlow: { value: 0 }, uPeel: { value: 0 }, uWorld: { value: new Matrix3() }, uBlock: { value: 0 }, uBytes: { value: 16 }, uSweep: { value: -9 },
    uDim: { value: 0 }, uPick: { value: 0 }, uBorn: { value: 0 }, uEnd: { value: 0 }, uDraw: { value: 0 }, uIgnite: { value: 0 }, uScale: { value: 1 }, uBright: { value: 1 },
    uLineFade: { value: 1 }, uRest: { value: 1 }, uGone: { value: 0 }, uFew: { value: 1 }, uStar: { value: new Vector3() }, uSun: { value: new Vector3() }, uPast: { value: new Array<number>(PAST).fill(0) },
    uLine: { value: new Array<number>(LINE).fill(0.5) }, uRect: { value: new Vector4() }, uLineColor: { value: new Vector3(0.5, 0.6, 1) }, uTrails: { value: 1 },
    uTicks: { value: 0 }, uBox: { value: 0 }, uPower: { value: 0 }, uBody: { value: 1 }, uShow: { value: 1 }, uSpread: { value: 1 },
  } satisfies Record<string, IUniform>;
  private readonly body: Mesh;
  private readonly air: Mesh;
  private readonly star: Mesh;
  private readonly trails: LineSegments;
  private readonly guides: LineSegments;
  private readonly ridges: Mesh;
  private readonly points: PointCloud;
  private readonly count: number;
  private readonly sites: Site[];
  private readonly chosen: { site: Site | null; show: number; x: number; y: number }[];
  private ratio: number;
  private width = 1;
  private height = 1;
  private born = 0;
  private place = 0;
  /** How far the light has become the line of the chart. */
  landed = 0;
  private step = -1;
  private bytes = 16;
  private pointer: [number, number] = [0, 0];
  private towards: [number, number] = [0, 0];
  private readonly costs: number[] = [];
  private share = 1;
  private first: { usual: number; ratio: number } | null = null;
  private isSettled = false;

  constructor(private readonly parts: Parts, land: Uint8Array, private readonly live: LiveStar) {
    const isSmall = Math.min(innerWidth, innerHeight) < 600;
    this.ratio = Math.min(devicePixelRatio, isSmall ? 1.75 : 1.6);
    this.renderer = new WebGLRenderer({ canvas: parts.canvas, antialias: false, alpha: false, powerPreference: "high-performance", stencil: false });
    this.renderer.outputColorSpace = LinearSRGBColorSpace;
    this.prepare();
    this.count = isSmall ? 34_000 : 78_000;

    const shader = (vertexShader: string, fragmentShader: string, isSolid = false) => new ShaderMaterial({
      vertexShader, fragmentShader, uniforms: this.uniforms,
      ...(isSolid ? {} : { transparent: true, depthWrite: false, blending: CustomBlending, blendSrc: OneFactor, blendDst: OneFactor }),
    });

    this.body = new Mesh(new SphereGeometry(0.994, 96, 64), shader(bodyVertex, bodyFragment, true));
    const air = shader(bodyVertex, airFragment);
    air.side = BackSide;
    this.air = new Mesh(new SphereGeometry(1.22, 64, 48), air);
    this.star = new Mesh(new PlaneGeometry(2, 2), shader(starVertex, starFragment));

    // Fewer points are brighter, so that the block is as dense.
    this.uniforms.uFew.value = Math.sqrt(78_000 / this.count);

    const made = makePoints(this.count, land);
    this.sites = made.sites;
    const geometry = new BufferGeometry();
    geometry.setAttribute("position", new BufferAttribute(new Float32Array(this.count * 3), 3));
    geometry.setAttribute("place", new BufferAttribute(made.place, 4));
    geometry.setAttribute("look", new BufferAttribute(made.look, 4));
    geometry.setAttribute("block", new BufferAttribute(made.block, 4));
    this.points = new PointCloud(geometry, shader(pointsVertex, pointsFragment));

    const trails = makeTrails(isSmall ? 130 : 270, 30, made.sites);
    const lines = new BufferGeometry();
    lines.setAttribute("position", new BufferAttribute(trails.along, 3));
    lines.setAttribute("from", new BufferAttribute(trails.from, 4));
    lines.setAttribute("to", new BufferAttribute(trails.to, 4));
    this.trails = new LineSegments(lines, shader(trailsVertex, lineFragment));
    this.guides = new LineSegments(makeGuides(), shader(guidesVertex, lineFragment));

    const ridges = makeRidges(isSmall ? 160 : 300, made.latitudes);
    const areas = new BufferGeometry();
    areas.setAttribute("position", new BufferAttribute(ridges.corner, 3));
    areas.setAttribute("from", new BufferAttribute(ridges.from, 3));
    areas.setIndex(new BufferAttribute(ridges.index, 1));
    const covering = shader(ridgesVertex, ridgesFragment);
    covering.blendDst = OneMinusSrcAlphaFactor;
    covering.side = DoubleSide;
    covering.depthTest = false;
    this.ridges = new Mesh(areas, covering);

    [this.body, this.air, this.star, this.guides, this.ridges, this.points, this.trails].forEach((object, index) => {
      object.frustumCulled = false;
      object.renderOrder = index;
      this.scene.add(object);
    });
    this.chosen = parts.labels.map(() => ({ site: null, show: 0, x: 0, y: 0 }));
  }

  /** What the renderer forgets when the browser takes the graphics away and gives them back. */
  private prepare() {
    this.renderer.setClearColor(0x0b0d1a, 1);
  }

  restore() {
    this.prepare();
    this.resize(this.width, this.height);
  }

  resize(width: number, height: number) {
    this.width = Math.max(width, 1);
    this.height = Math.max(height, 1);
    this.renderer.setPixelRatio(this.ratio);
    this.renderer.setSize(this.width, this.height, false);
  }

  /** Where the pointer is, from -1 to 1. The camera follows it a little. */
  point(x: number, y: number) {
    this.towards = [x, y];
  }

  /** Draws one picture. `elapsed` is 0 for a picture that stands still. */
  draw(view: View, elapsed: number, now: number) {
    const { uniforms: u } = this;
    const isStill = elapsed === 0;
    const seconds = Math.min(elapsed / 1000, 0.1);
    const closer = (value: number, wanted: number, speed: number) => (isStill ? wanted : mix(value, wanted, 1 - Math.exp(-seconds * speed)));
    // The page scrolls in steps, and the camera doesn't. After a jump it doesn't fly through everything.
    this.place = Math.abs(view.place - this.place) > 1.4 ? view.place : closer(this.place, view.place, 6.5);
    this.landed = closer(this.landed, view.landed, 8);
    this.born = isStill ? 1 : Math.min(this.born + seconds / 2.6, 1);
    this.pointer = [closer(this.pointer[0], this.towards[0], 2.5), closer(this.pointer[1], this.towards[1], 2.5)];
    const at = this.place, isEnd = at >= 5.5;
    const aspect = this.width / this.height;

    u.uTime.value = (now / 1000) % 10_000;
    const flow = (now % TURN_MS) / TURN_MS;
    u.uFlow.value = flow;
    u.uBorn.value = this.born;
    placeCamera(this.camera, at, aspect, isEnd ? [this.pointer[0] * 0.4, this.pointer[1] * 0.4] : this.pointer, (2 * view.lift) / this.height);
    u.uScale.value = (this.height * this.ratio * this.camera.projectionMatrix.elements[5]!) / 2;

    // The planet stands upright first. Then it lies down, so that it can be unrolled like a carpet.
    const roll = 1 - smooth(1.02, 1.62, at);
    const turned = new Quaternion().setFromEuler(new Euler(0.2 * roll, 0, 0)).multiply(new Quaternion().setFromEuler(new Euler(0, 0, (Math.PI / 2 - 0.3) * roll)));
    u.uWorld.value.setFromMatrix4(new Matrix4().makeRotationFromQuaternion(turned));
    u.uPeel.value = smooth(1.5, 2.16, at);
    u.uBlock.value = smooth(2.64, 3.06, at);
    const step = at < 3.1 ? 0 : at < 3.23 ? 1 : at < 3.36 ? 2 : 3;
    this.bytes = closer(this.bytes, SIZES[step]!, 5);
    u.uBytes.value = this.bytes;
    const shown = at >= 2.85 && at < 3.9 ? step : -1;
    if (shown !== this.step) this.parts.onStep((this.step = shown));
    u.uTicks.value = smooth(1.95, 2.2, at) * (1 - smooth(2.62, 2.8, at)) * 0.5;
    u.uBox.value = smooth(2.92, 3.08, at) * (1 - smooth(3.62, 3.76, at)) * 0.34;
    u.uTrails.value = 1 - smooth(1.46, 1.6, at);
    u.uSweep.value = mix(-2.6, -0.9, smooth(3.48, 3.7, at));
    u.uDim.value = smooth(3.48, 3.52, at);
    u.uGone.value = view.chart ? 0.75 * smooth(3.8, 3.9, at) + 0.25 * smooth(4.1, 4.3, at) : smooth(3.82, 3.95, at);
    u.uRest.value = 1 - smooth(3.7, 3.84, at);
    u.uBright.value = isEnd ? 1 : 1 - 0.55 * smooth(4.3, 4.9, at);

    // The light of the star now, and a few seconds ago. It takes that time to roll over the planet.
    const lightAt = (time: number) => Math.min(Math.max(((this.live.at(time) ?? 9) - 7.5) / 84, 0), 1);
    const power = lightAt(now);
    for (let index = 0; index < PAST; index++) u.uPast.value[index] = lightAt(now - index * 420);
    u.uPower.value = power;
    const far = smooth(1.35, 2.1, at), low = smooth(2.7, 3, at);
    const star = u.uStar.value;
    if (isEnd) {
      const isNarrow = aspect < 1;
      star.set(isNarrow ? 0.2 : 1.75, isNarrow ? 1.85 : 0.55, 0);
      const end = at - 6;
      u.uEnd.value = smooth(-0.15, 0.2, end);
      u.uDraw.value = isStill ? 1 : smooth(0.3, 0.86, end);
      u.uIgnite.value = smooth(0.66, 1, end) * (0.5 + power * 0.5);
      for (let index = 0; index < LINE; index++) u.uLine.value[index] = lightAt(now - (LINE - 1 - index) * 1400);
      u.uShow.value = smooth(0, 0.4, end);
      u.uPower.value = power * 0.7 + 0.3 * smooth(0.66, 1, end);
      u.uSpread.value = 4.6 * mix(0.35, 1, smooth(0.55, 1, end));
      u.uPick.value = 0;
    } else {
      // On a phone it rises behind the planet.
      star.set(mix(aspect < 1 ? 1.2 : 1.95, 46, far), mix(aspect < 1 ? 2 : 2.2, 9, far), mix(-4.3, -32, far));
      u.uEnd.value = u.uDraw.value = u.uIgnite.value = 0;
      u.uSpread.value = mix(4.2, 26, far);
      u.uShow.value = (0.2 + 0.8 * this.born) * (1 - low);
      u.uPick.value = view.chart ? this.landed : 0;
      if (view.chart) this.layLine(view.chart);
    }
    u.uSun.value.copy(star).normalize();

    const closed = 1 - smooth(1.5, 1.62, at);
    u.uBody.value = closed * this.born;
    this.body.visible = this.air.visible = closed > 0 && !isEnd;
    this.body.scale.setScalar(Math.max(closed, 0.001));
    this.star.position.copy(star);
    this.star.visible = u.uShow.value > 0.002;
    this.trails.visible = u.uTrails.value > 0.01 && !isEnd;
    this.ridges.visible = at > 1.5 && at < 2.95;
    this.guides.visible = u.uTicks.value + u.uBox.value > 0.002 && !isEnd;
    this.points.geometry.setDrawRange(0, Math.round(this.count * this.share));

    this.renderer.render(this.scene, this.camera);
    this.placeLabels(at, flow, now, isStill, seconds, turned);
    if (!isStill) this.keepUp(elapsed);
  }

  /** One strand becomes the line of the chart, exactly where that is. */
  private layLine({ left, top, right, bottom, heights, color }: NonNullable<View["chart"]>) {
    const { uniforms: u } = this, shape = smooth(0.2, 0.8, this.landed);
    u.uRect.value.set(left * 2 - 1, 1 - top * 2, right * 2 - 1, 1 - bottom * 2);
    for (let index = 0; index < LINE; index++) u.uLine.value[index] = mix(valueOf(LABELLED[0], index / (LINE - 1)), heights[index]!, shape);
    u.uLineColor.value.set(mix(0.62, color[0], shape), mix(0.62, color[1], shape), mix(1, color[2], shape));
    u.uLineFade.value = 1 - smooth(0.9, 1, this.landed);
  }

  private readonly scratch = new Vector3();

  /** A place on the planet as the vertex shader has it, or at the near end of a strand. */
  private project(latitude: number, w: number, turned: Quaternion): { x: number; y: number; facing: number } {
    const angle = (w - 0.5) * 2 * Math.PI;
    const at = this.scratch.set(Math.sin(latitude), -Math.cos(latitude) * Math.cos(angle), Math.cos(latitude) * Math.sin(angle)).applyQuaternion(turned);
    const { position } = this.camera;
    const facing = at.x * (position.x - at.x) + at.y * (position.y - at.y) + at.z * (position.z - at.z);
    at.project(this.camera);
    return { x: at.x, y: at.y, facing };
  }

  private placeLabels(at: number, flow: number, now: number, isStill: boolean, seconds: number, turned: Quaternion) {
    const isNarrow = this.width < 700;
    const onPlanet = smooth(0.72, 0.95, at) * (1 - smooth(1.44, 1.52, at)), onStrands = smooth(2.02, 2.16, at) * (1 - smooth(2.58, 2.68, at));
    const isRight = ({ x, y, facing }: { x: number; y: number; facing: number }) =>
      facing > 0.05 && (isNarrow ? x > -0.8 && x < 0.1 && y > 0.02 && y < 0.62 : x > -0.3 && x < 0.62 && y > -0.86 && y < -0.1);
    // Two boxes on the planet never cover each other: the later one leaves and looks for another place.
    const isCovered = (index: number, { x, y }: { x: number; y: number }) => this.chosen.some((other, otherIndex) =>
      otherIndex < index && other.show > 0 && Math.abs(other.y - y) * this.height < 88 && Math.abs(other.x - x) * this.width < 600);
    // At the strands the nearest one has the lowest box, and each further one is above it.
    let above = Infinity;
    this.parts.labels.forEach((label, index) => {
      const strand = LABELLED[index]!, state = this.chosen[index]!;
      let x = 0, y = 0, show = 0, stalk = 36;
      if (onPlanet > 0) {
        const found = state.site && this.project(state.site.latitude, wrapped(state.site.u - flow), turned);
        const stays = found && isRight(found) && !isCovered(index, found);
        state.show = isStill ? (stays ? 1 : 0) : Math.min(Math.max(state.show + (stays ? seconds * 3 : -seconds * 5), 0), 1);
        if (found) [x, y] = [found.x, found.y];
        if (state.show <= 0 && !stays) {
          for (let attempt = 0; attempt < 40; attempt++) {
            const site = this.sites[Math.floor(Math.random() * this.sites.length)]!;
            const place = this.project(site.latitude, wrapped(site.u - flow), turned);
            const isFree = this.chosen.every((other, otherIndex) => otherIndex === index || other.show === 0 || Math.abs(other.y - place.y) > 0.2);
            if (!isRight(place) || !isFree) continue;
            Object.assign(state, { site, show: isStill ? 1 : 0.01, x: place.x, y: place.y });
            [x, y] = [place.x, place.y];
            break;
          }
        }
        [state.x, state.y] = [x, y];
        show = state.show * onPlanet;
      } else if (onStrands > 0) {
        this.scratch.set((strand / (STRANDS - 1) - 0.5) * WIDTH, -1 + valueOf(strand, flow) * HEIGHT, LENGTH / 2).project(this.camera);
        [x, y] = [this.scratch.x, this.scratch.y];
        state.site = null;
        state.show = 0;
        show = onStrands * (isNarrow && index === 1 ? 0 : 1);
        stalk = [44, 60, 76][index]!;
        if (show > 0) {
          const foot = ((1 - y) / 2) * this.height;
          stalk = Math.max(stalk, foot - above + 8);
          above = foot - stalk - 30;
        }
      }
      const { element, value } = label;
      element.style.setProperty("--stalk", `${stalk.toFixed(1)}px`);
      // Its box stays on the screen.
      element.style.setProperty("--push", `${Math.min(this.width - ((x + 1) / 2) * this.width - 290, 0).toFixed(0)}px`);
      element.style.opacity = show.toFixed(2);
      element.style.visibility = show > 0.01 ? "visible" : "hidden";
      element.style.transform = `translate3d(${(((x + 1) / 2) * this.width).toFixed(1)}px, ${(((1 - y) / 2) * this.height).toFixed(1)}px, 0)`;
      if (show > 0.01) {
        const height = valueOf(strand, (Math.floor(now / 400) * 400 % TURN_MS) / TURN_MS);
        const text = [`${(10.6 + height * 3.2).toFixed(2)} °C`, `${(24 + height * 140).toFixed(0)} ms`, `${(height * 2480).toFixed(0)} W`][index]!;
        if (value.textContent !== text) value.textContent = text;
      }
    });

    const times = smooth(2.06, 2.2, at) * (1 - smooth(2.58, 2.68, at));
    this.parts.ticks.forEach((element, index) => {
      const step = 10_000, time = Math.floor(now / step - 0.35) * step - index * step;
      const w = 1 - (now - time) / TURN_MS;
      this.scratch.set(-WIDTH / 2 - 0.12, -1, (w - 0.5) * LENGTH).project(this.camera);
      const show = this.scratch.z < 1 ? times : 0;
      element.style.opacity = (show * (1 - index * 0.13)).toFixed(2);
      element.style.transform = `translate3d(${(((this.scratch.x + 1) / 2) * this.width).toFixed(1)}px, ${(((1 - this.scratch.y) / 2) * this.height).toFixed(1)}px, 0) translate(-100%, -50%)`;
      const text = tickNames.format(time);
      if (element.textContent !== text) element.textContent = text;
    });
  }

  /** If pictures take too long, there are fewer pixels, and then fewer points. */
  private keepUp(elapsed: number) {
    if (elapsed > 120 || this.isSettled) return;
    this.costs.push(elapsed);
    if (this.costs.length < 70) return;
    const usual = this.costs.sort((a, b) => a - b)[Math.floor(this.costs.length * 0.6)]!;
    this.costs.length = 0;
    if (usual < 21) return;
    this.first ??= { usual, ratio: this.ratio };
    if (this.ratio > 1) this.ratio = Math.max(this.ratio * 0.8, 1);
    else if (this.share > 0.45) this.share *= 0.8;
    else {
      this.isSettled = true;
      // Nothing helped, so the device itself limits the pictures, for example to save power. Then they can be good ones.
      if (usual > this.first.usual * 0.9) (this.ratio = this.first.ratio), (this.share = 1);
    }
    this.resize(this.width, this.height);
  }

  stop() {
    for (const object of [this.body, this.air, this.star, this.guides, this.ridges, this.points, this.trails]) {
      object.geometry.dispose();
      (object.material as Material).dispose();
    }
    this.renderer.dispose();
    this.renderer.forceContextLoss();
  }
}

const wrapped = (value: number) => value - Math.floor(value);

function makeGuides(): BufferGeometry {
  const at: number[] = [], kind: number[] = [];
  const line = (from: [number, number, number], to: [number, number, number], type: number, value: number) => {
    at.push(...from, ...to);
    kind.push(type, value, type, value);
  };
  // One line for each ten seconds.
  for (let index = 0; index < TURN_MS / 10_000; index++) line([-WIDTH / 2 - 0.05, -1, 0], [WIDTH / 2 + 0.05, -1, 0], 0, index / (TURN_MS / 10_000));
  // 16 cubes, one for each byte. The edges outside are brighter.
  const [long, high, deep] = BLOCK;
  for (let y = 0; y <= 2; y++) for (let z = 0; z <= 2; z++) line([-long / 2, (y / 2 - 0.5) * high, (z / 2 - 0.5) * deep], [long / 2, (y / 2 - 0.5) * high, (z / 2 - 0.5) * deep], 1, y === 1 || z === 1 ? 0.4 : 1);
  for (let x = 0; x <= 4; x++) {
    const isEnd = x === 0 || x === 4, left = (x / 4 - 0.5) * long;
    for (let side = 0; side <= 2; side++) {
      const value = side === 1 || !isEnd ? 0.4 : 1;
      line([left, (side / 2 - 0.5) * high, -deep / 2], [left, (side / 2 - 0.5) * high, deep / 2], 1, value);
      line([left, -high / 2, (side / 2 - 0.5) * deep], [left, high / 2, (side / 2 - 0.5) * deep], 1, value);
    }
  }
  const geometry = new BufferGeometry();
  geometry.setAttribute("position", new BufferAttribute(new Float32Array(at), 3));
  geometry.setAttribute("kind", new BufferAttribute(new Float32Array(kind), 2));
  return geometry;
}
