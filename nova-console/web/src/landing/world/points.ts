/** How many series the planet opens into. */
export const STRANDS = 26;
/** The strands of the three readings that have labels: a temperature, the answers of a website, and an oven. */
export const LABELLED = [6, 10, 14] as const;
/** The strand that becomes the line of the chart, which is the temperature. */
export const PICKED = LABELLED[0];

const TURN = Math.PI * 2;

/** A repeatable random number from 0 to 1, so that the planet is the same for everybody. */
function randomNumbers(seed: number) {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let bits = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    bits = (bits + Math.imul(bits ^ (bits >>> 7), 61 | bits)) ^ bits;
    return ((bits ^ (bits >>> 14)) >>> 0) / 4294967296;
  };
}

/**
 * The value of a series at a place along it, from 0 to 1. After a full turn it starts again without a step. They have
 * the shapes that real readings have: days, devices that switch on and off, bursts, counters, and eruptions.
 */
export function valueOf(strand: number, u: number): number {
  const phase = (strand * 0.381966) % 1;
  const wave = (times: number, shift: number) => Math.sin((u * times + shift) * TURN);
  const saw = (times: number) => (((u * times + phase) % 1) + 1) % 1;
  switch (strand % 6) {
    case 0: return 0.5 + 0.27 * wave(3, phase) + 0.1 * wave(7, phase * 2) + 0.05 * wave(19, phase * 3);
    case 1: return 0.36 + 0.14 * wave(2, phase) + 0.12 * wave(5, phase * 3) + 0.045 * wave(31, phase);
    case 2: return (wave(5, phase) > 0.1 ? 0.8 : 0.1) + 0.03 * wave(43, phase);
    case 3: { const age = saw(4); return 0.12 + 0.82 * Math.min(age / 0.05, 1) ** 2 * Math.exp(-Math.max(age - 0.05, 0) * 5.5); }
    case 4: return 0.16 + 0.55 * Math.max(wave(9, phase) * wave(4, phase * 2), 0) ** 1.5 + 0.06 * wave(27, phase);
    default: return 0.08 + 0.74 * saw(3) * Math.min((1 - saw(3)) * 24, 1);
  }
}

export type Site = { latitude: number; u: number; strand: number };
export type Points = {
  count: number;
  /** Latitude, place along the turn of the planet, place along the strand, and the strand. */
  place: Float32Array;
  /** Value, kind (0 land, 1 sea, 2 dust), and two random numbers. */
  look: Float32Array;
  /** Place in the block, from 0 to 1, and how bright the place is on the planet. */
  block: Float32Array;
  /** Places on land, for labels and trails. */
  sites: Site[];
  /** Where each strand comes from on the planet. */
  latitudes: number[];
};

/** Everything that the points need for all of their shapes. The shaders do the rest. */
export function makePoints(count: number, land: Uint8Array): Points {
  const random = randomNumbers(7);
  const isLand = (latitude: number, longitude: number) => {
    const y = Math.min(Math.max(Math.floor((0.5 - latitude / Math.PI) * 360), 0), 359);
    const x = ((Math.floor((longitude / TURN + 0.5) * 720) % 720) + 720) % 720;
    return (land[(y * 720 + x) >> 3]! >> (x & 7)) & 1;
  };

  const dust = Math.round(count * 0.17), sea = Math.round(count * 0.14), onLand = count - dust - sea;
  type One = { latitude: number; u: number; kind: number; bright: number };
  const all: One[] = [];
  // An even spiral over the sphere, of which the places on land are kept. It looks like a map and not like noise.
  const GOLDEN = Math.PI * (3 - Math.sqrt(5));
  const spiral = (total: number, kind: number, wanted: number, isRight: (latitude: number, longitude: number) => boolean) => {
    const found: One[] = [];
    for (let index = 0; index < total; index++) {
      const latitude = Math.asin(1 - (2 * (index + 0.5)) / total);
      const longitude = ((index * GOLDEN) % TURN) - Math.PI;
      if (!isRight(latitude, longitude)) continue;
      const near = 0.016;
      const coast = kind === 0 && [[near, 0], [-near, 0], [0, near / Math.cos(latitude)], [0, -near / Math.cos(latitude)]].some(([a, b]) => !isLand(latitude + a!, longitude + b!));
      // Where people are, there are more lights: a few soft fields of them, and not a map of any city.
      const field = Math.max(Math.sin(latitude * 9 + 1.3) * Math.sin(longitude * 7) + Math.sin(latitude * 23 + longitude * 17) * 0.5, 0);
      const bright = kind ? 0.3 : 0.34 + (coast ? 0.45 : 0) + field * 0.3 + (random() < 0.035 ? 1.1 : 0);
      found.push({ latitude, u: 0.5 - longitude / TURN, kind, bright });
    }
    // Which ones are left out is random, so that no seam shows.
    for (let index = found.length - 1; index > 0; index--) {
      const other = Math.floor(random() * (index + 1));
      [found[index], found[other]] = [found[other]!, found[index]!];
    }
    all.push(...found.slice(0, wanted));
  };
  spiral(Math.round(onLand / 0.279), 0, onLand, (latitude, longitude) => Boolean(isLand(latitude, longitude)) && latitude > -1.36);
  spiral(Math.round(sea / 0.7), 1, sea, (latitude, longitude) => !isLand(latitude, longitude));
  while (all.length < count) all.push({ latitude: Math.asin(random() * 2 - 1), u: random(), kind: 2, bright: 0.4 + random() ** 3 });

  const indexes = () => Array.from(all, (_, index) => index);

  // Bands of latitude become strands, and the order around the planet becomes the order along them. So neighbors stay
  // neighbors, and one can see that they are the same points.
  const latitudes: number[] = [];
  const ranks = new Float32Array(count), strands = new Uint8Array(count);
  const byKind = (isDust: boolean) => {
    const members = indexes().filter((index) => (all[index]!.kind === 2) === isDust).sort((a, b) => all[a]!.latitude - all[b]!.latitude);
    const size = members.length / STRANDS;
    for (let strand = 0; strand < STRANDS; strand++) {
      const band = members.slice(Math.round(strand * size), Math.round((strand + 1) * size)).sort((a, b) => all[a]!.u - all[b]!.u);
      if (!isDust) latitudes.push(band.reduce((sum, index) => sum + all[index]!.latitude, 0) / band.length);
      band.forEach((index, rank) => { ranks[index] = (rank + 0.5) / band.length; strands[index] = strand; });
    }
  };
  byKind(false);
  byKind(true);

  // A grid for the block. The points are dealt to it in the order of the strands, so each strand folds into its layers.
  const deep = Math.round(Math.cbrt(count / 2)), high = deep, long = Math.ceil(count / (deep * high));
  const order = indexes().sort((a, b) => strands[a]! - strands[b]! || ranks[a]! - ranks[b]!);
  const cells = new Float32Array(count * 3);
  order.forEach((index, position) => {
    const row = position % long, layer = Math.floor(position / long);
    cells[index * 3] = (row + 0.5) / long;
    cells[index * 3 + 1] = (Math.floor(layer / deep) + 0.5) / high;
    cells[index * 3 + 2] = ((layer % deep) + 0.5) / deep;
  });

  // Written in a random order, so that drawing fewer of them thins everything evenly.
  const shuffled = indexes();
  for (let index = count - 1; index > 0; index--) {
    const other = Math.floor(random() * (index + 1));
    [shuffled[index], shuffled[other]] = [shuffled[other]!, shuffled[index]!];
  }
  const place = new Float32Array(count * 4), look = new Float32Array(count * 4), block = new Float32Array(count * 4);
  shuffled.forEach((from, to) => {
    const one = all[from]!, strand = strands[from]!, rank = ranks[from]!;
    place.set([one.latitude, one.u, rank, strand], to * 4);
    look.set([valueOf(strand, rank), one.kind, random(), random()], to * 4);
    block.set([cells[from * 3]!, cells[from * 3 + 1]!, cells[from * 3 + 2]!, one.bright], to * 4);
  });
  const sites = order.filter((index) => all[index]!.kind === 0 && Math.abs(all[index]!.latitude) < 1.1 && random() < 0.05)
    .map((index) => ({ latitude: all[index]!.latitude, u: all[index]!.u, strand: strands[index]! }));
  return { count, place, look, block, sites, latitudes };
}

export type Trails = { count: number; from: Float32Array; to: Float32Array; along: Float32Array };

/** Lines of light between places on land, and straight up from them. */
export function makeTrails(count: number, steps: number, sites: Site[]): Trails {
  const random = randomNumbers(11);
  const vertices = count * steps * 2;
  const from = new Float32Array(vertices * 4), to = new Float32Array(vertices * 4), along = new Float32Array(vertices * 3);
  const distance = (a: Site, b: Site) => {
    const turn = (a.u - b.u) * TURN;
    return Math.acos(Math.min(Math.sin(a.latitude) * Math.sin(b.latitude) + Math.cos(a.latitude) * Math.cos(b.latitude) * Math.cos(turn), 1));
  };
  let vertex = 0;
  for (let index = 0; index < count; index++) {
    const start = sites[Math.floor(random() * sites.length)]!;
    const isUpright = index % 3 === 0;
    let end = start;
    for (let attempt = 0; !isUpright && attempt < 30; attempt++) {
      end = sites[Math.floor(random() * sites.length)]!;
      const far = distance(start, end);
      if (far > 0.25 && far < 1.15) break;
    }
    const seed = random(), strand = Math.floor(random() * STRANDS);
    for (let step = 0; step < steps; step++) {
      for (const offset of [0, 1]) {
        from.set([start.latitude, start.u, strand, seed], vertex * 4);
        to.set([end.latitude, end.u, isUpright ? 1 : 0, random()], vertex * 4);
        along.set([(step + offset) / steps, 0, 0], vertex * 3);
        vertex++;
      }
    }
  }
  return { count: vertices, from, to, along };
}

export type Ridges = { corner: Float32Array; from: Float32Array; index: Uint32Array };

/** The area below each series, in short pieces, so that it can move and start again at any place. */
export function makeRidges(pieces: number, latitudes: number[]): Ridges {
  const total = STRANDS * pieces;
  const corner = new Float32Array(total * 12), from = new Float32Array(total * 12), index = new Uint32Array(total * 6);
  for (let piece = 0; piece < total; piece++) {
    // The camera is on the left, so the ones on the right come first and the others cover them.
    const strand = STRANDS - 1 - Math.floor(piece / pieces), start = piece % pieces;
    for (let side = 0; side < 4; side++) {
      const u = (start + (side >> 1)) / pieces;
      corner.set([u, side & 1, valueOf(strand, u)], (piece * 4 + side) * 3);
      from.set([(start + 0.5) / pieces, latitudes[strand]!, strand], (piece * 4 + side) * 3);
    }
    index.set([0, 1, 2, 2, 1, 3].map((side) => piece * 4 + side), piece * 6);
  }
  return { corner, from, index };
}
