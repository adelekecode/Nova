import { STRANDS, PICKED } from "./points.ts";

/** How long and wide the strands are, how high their values, and the size of the block. The planet has the radius 1. */
export const LENGTH = 24, WIDTH = 8.4, HEIGHT = 0.95;
export const BLOCK = [4.4, 2.2, 2.2] as const;
export const PAST = 16, LINE = 128;

// Cool when faint, and warm when bright, as in the flat light curve.
const colors = /* glsl */ `
vec3 heat(float share) {
  vec3 color = mix(vec3(.36, .42, .96), vec3(.55, .44, .92), smoothstep(0., .25, share));
  color = mix(color, vec3(.90, .38, .60), smoothstep(.2, .52, share));
  color = mix(color, vec3(1., .63, .36), smoothstep(.48, .8, share));
  return mix(color, vec3(1., .89, .70), smoothstep(.78, 1., share));
}
float grain(vec2 at) { return fract(sin(dot(at, vec2(12.9898, 78.233))) * 43758.5453) - .5; }
`;

/** Where a place of the planet is, at each moment between the sphere and the strands. */
const shape = /* glsl */ `
const float PI = 3.14159265;
uniform float uFlow, uPeel, uTime;
uniform mat3 uWorld;

float ease(float x) { x = clamp(x, 0., 1.); return x * x * x * (x * (x * 6. - 15.) + 10.); }

/** How far this strand has left the sphere. They leave one after the other, like the peel of an orange. */
float opened(float strand) {
  float side = strand / ${(STRANDS - 1).toFixed(1)} - .5;
  return ease(uPeel * 1.75 - (.5 - side) * .75);
}

/** w is the age: 1 is now, and 0 the oldest. */
vec3 unrolled(float latitude, float w, float strand, float open) {
  float side = strand / ${(STRANDS - 1).toFixed(1)} - .5;
  float curl = max(1. - open, .0005);
  float angle = (w - .5) * 2. * PI;
  float ring = mix(cos(latitude), 1., open);
  float stretch = mix(1., ${(LENGTH / (2 * Math.PI)).toFixed(4)}, open * open);
  vec3 at;
  at.x = mix(sin(latitude), side * ${WIDTH.toFixed(2)}, open);
  at.y = -ring + ring * (1. - cos(angle * curl)) / curl;
  at.z = ring * sin(angle * curl) / curl * stretch;
  return mix(uWorld * at, at, open);
}
`;

export const pointsVertex = /* glsl */ `
attribute vec4 place, look, block;
uniform float uBlock, uBytes, uSweep, uDim, uPick, uBorn, uEnd, uDraw, uIgnite, uScale, uBright, uLineFade, uRest, uGone, uFew;
uniform vec3 uStar, uSun;
uniform float uPast[${PAST}], uLine[${LINE}];
uniform vec4 uRect;
uniform vec3 uLineColor;
varying vec3 vColor;
varying float vSoft;
${shape}
${colors}

float past(float back) {
  float at = clamp(back, 0., 1.) * ${(PAST - 1).toFixed(1)};
  int low = int(floor(at));
  return mix(uPast[low], uPast[min(low + 1, ${PAST - 1})], fract(at));
}
float lineAt(float x) {
  float at = clamp(x, 0., 1.) * ${(LINE - 1).toFixed(1)};
  int low = int(floor(at));
  return mix(uLine[low], uLine[min(low + 1, ${LINE - 1})], fract(at));
}
vec3 direction(float a, float b) {
  float y = a * 2. - 1., r = sqrt(max(1. - y * y, 0.));
  return vec3(cos(b * 2. * PI) * r, y, sin(b * 2. * PI) * r);
}

void main() {
  float latitude = place.x, strand = place.w;
  float value = look.x, kind = look.y, r1 = look.z, r2 = look.w;
  bool isDust = kind > 1.5;
  float open = opened(strand);

  // The turning planet and the moving strands are the same movement: time.
  float w = fract(mix(place.y, place.z, open) - uFlow);
  vec3 at = unrolled(latitude, w, strand, open);

  // On the planet.
  vec3 normal = normalize(at);
  float toSun = dot(normal, uSun);
  float light = past(acos(clamp(toSun, -1., 1.)) / PI);
  float lit = light * (.10 + 1.15 * pow(clamp((toSun + .62) / 1.62, 0., 1.), 1.7));
  float twinkle = .8 + .2 * sin(uTime * (1. + r2 * 2.) + r1 * 40.);
  vec3 planetColor = mix(vec3(.43, .49, .86), vec3(.72, .76, 1.), block.w * .7) * block.w * twinkle;
  vec3 glow = heat(clamp(light * .30 + lit * .62, 0., 1.));
  planetColor = planetColor * (.78 - .5 * min(lit * 1.4, 1.)) + glow * glow * lit * (.45 + block.w) * 1.5;
  float planetSize = .0066 + .0034 * step(1.2, block.w);
  if (kind > .5) { planetColor *= .95; planetSize = .0050; }

  // In the strands. Dust falls below the values and makes their shape easy to see.
  float depth = isDust ? pow(r1, 1.6) : 1.;
  float age = 1. - w;
  float fresh = exp(-age * 42.);
  vec3 strandAt = at;
  strandAt.y += value * ${HEIGHT.toFixed(2)} * depth + (isDust ? 0. : (r1 - .5) * .016);
  strandAt.x += (isDust ? (r2 - .5) * .05 : (r2 - .5) * .012);
  // A new reading falls into its place.
  strandAt.y += pow(clamp(1. - age * (70. + r2 * 60.), 0., 1.), 2.) * (.25 + r1 * .9);
  vec3 strandColor = heat(value * .95) * (isDust ? .16 * (1. - depth) + .05 : .62);
  strandColor += heat(.5 + value * .5) * fresh * (isDust ? .25 : 1.25);
  strandColor *= mix(1., smoothstep(0., .22, w), open);
  // A pulse runs through each series from time to time.
  float pulse = fract(w * 1. + uTime * .11 + strand * .381966);
  strandColor += heat(value) * smoothstep(.985, 1., pulse) * (isDust ? .1 : .9);
  float strandSize = isDust ? .012 : .0165;

  vec3 world;
  vec3 color;
  float size;
  if (isDust && open < 1.) {
    // Around the planet the dust is the sky.
    vec3 sky = direction(r1, place.y) * (7. + 16. * r2);
    world = mix(sky, strandAt, open);
    color = mix(vec3(.62, .68, 1.) * (.08 + .6 * block.w * block.w) * twinkle, strandColor, open);
    size = mix(.028 + .03 * r2, strandSize, open);
  } else {
    world = mix(at, strandAt, smoothstep(.35, 1., open));
    color = mix(planetColor, strandColor, smoothstep(.15, .85, open));
    // While it opens, the edge that is cut glows.
    float edge = smoothstep(.10, .0, min(w, 1. - w)) * open * (1. - open) * 4.;
    color += vec3(1., .62, .42) * edge * .8;
    color *= 1. + 1.6 * open * (1. - open) * 4. * .5;
    size = mix(planetSize, strandSize, open);
  }

  // At first the points come together.
  float born = ease(uBorn * 1.6 - r1 * .6);
  if (!isDust) world *= 1. + (1. - born) * (.35 + r2 * 1.6);
  color *= born;

  // In the block. Its length is the number of bytes, so its volume is in true proportion.
  float folded = ease(uBlock * 1.8 - (.5 - abs(w - .5)) * 1.1 - r1 * .25);
  if (folded > 0.) {
    vec3 cell = block.xyz - .5;
    float full = uBytes / 16.;
    vec3 inBlock = vec3((block.x * full - .5) * ${BLOCK[0].toFixed(2)}, cell.y * ${BLOCK[1].toFixed(2)}, cell.z * ${BLOCK[2].toFixed(2)});
    inBlock += (vec3(r1, r2, fract(r1 * 7.3 + r2)) - .5) * .022 * vec3(full, 1., 1.);
    float way = sin(folded * PI);
    float turn = way * (1.1 + r1 * .5);
    vec3 moved = mix(world, inBlock, folded);
    moved.yz = mat2(cos(turn), sin(turn), -sin(turn), cos(turn)) * moved.yz;
    moved.y += way * .5 * (r2 - .3);
    world = moved;
    float shell = max(max(abs(cell.x) * 2., abs(cell.y) * 2.), abs(cell.z) * 2.);
    float wave = .5 + .5 * sin(block.x * 9. * full - uTime * 1.3 + cell.y * 5. + cell.z * 3.);
    float dense = pow(16. / uBytes, .13);
    vec3 blockColor = heat(.12 + value * .55 + .22 * (dense - 1.)) * (.17 + .26 * smoothstep(.9, 1., shell) + .10 * wave) * dense * uFew;
    color = mix(color, blockColor, smoothstep(.25, 1., folded)) + heat(.45 + .4 * r1) * way * .22;
    size = mix(size, .019, folded);
    // The light that looks for the answer.
    float near = (world.x - uSweep) / .16;
    color += vec3(1., .80, .58) * exp(-near * near) * .36 * step(.001, uDim);
    bool isFound = strand == ${PICKED.toFixed(1)} && !isDust;
    float passed = step(world.x, uSweep) * uDim;
    color *= isFound ? mix(1., 1.4, passed) * (1. - uGone) : mix(1., .16, passed) * uRest;
  }

  vec4 view = viewMatrix * vec4(world, 1.);
  vec4 clip = projectionMatrix * view;
  float pixels = size * uScale / max(-view.z, .05);
  // Right in front of the eye they would be large spots.
  color *= smoothstep(.04, .5, -view.z);

  // One strand rises, becomes a line, and lies down on the chart. uRect is its place on the screen.
  if (uPick > 0. && strand == ${PICKED.toFixed(1)} && !isDust) {
    float up = ease(uPick * 1.7 - (1. - place.z) * .7);
    float x = place.z;
    vec2 line = vec2(mix(uRect.x, uRect.z, x), mix(uRect.w, uRect.y, lineAt(x)));
    vec2 from = clip.xy / max(clip.w, .05);
    vec2 moved = mix(from, line, up);
    moved.y += sin(up * PI) * (.16 + .1 * r1);
    clip = vec4(moved, 0., 1.);
    color = mix(color, uLineColor * 1.1 + vec3(1., .8, .6) * .5 * (1. - up), up) * mix(1., uLineFade, up);
    pixels = mix(pixels, uScale * .0031, up);
  }

  // At the end everything is one curve again, and then the star.
  if (uEnd > 0.) {
    float x = min(place.z + uDraw * 1.25 * (.85 + .3 * r1), 1.);
    float there = step(1., x);
    float spread = (r1 + r2 - 1.);
    vec3 curve = vec3(mix(-7.5, uStar.x, x), 0., uStar.z);
    float height = lineAt(x);
    curve.y = mix(-1.7, uStar.y, height) + spread * spread * spread * .35 + (isDust ? -r1 * height * 1.6 : 0.);
    vec3 out1 = direction(fract(r1 * 17.3 + strand * .13), fract(r2 + uTime * .006 * (.4 + r1)));
    float away = fract(r2 * 9.7 + uTime * .022 * (.5 + r1));
    float radius = .04 + .30 * pow(r1, .6) + .02 * sin(uTime * .9 + r1 * 30.) + uIgnite * (.10 + 4.6 * pow(away, 2.1));
    float far = clamp((radius - .2) / 4.6, 0., 1.);
    // Light that runs outward again and again.
    float front = fract(uTime * .09) * 5.6;
    float ring = exp(-pow((radius - front) * 3.2, 2.)) * (1. - front / 5.6) * uIgnite;
    vec3 corona = uStar + out1 * radius * ease(uDraw * 1.6 - .5);
    vec3 final = mix(curve, corona, there);
    vec4 finalView = viewMatrix * vec4(final, 1.);
    clip = projectionMatrix * finalView;
    color = mix(heat(height) * (isDust ? .10 : .42), heat(.92 - far * 1.5) * ((.05 + uIgnite * .22) * min(radius * 2.6, 1.) * exp(-far * 2.6) * smoothstep(1., .9, away) + ring * .55), there);
    color *= uEnd;
    pixels = (isDust ? .016 : .021) * uScale / -finalView.z;
  }

  gl_Position = clip;
  // A point can't be smaller than a pixel, so it gets darker in its place.
  float least = 1.6;
  color *= pow(min(pixels / least, 1.), 1.5);
  gl_PointSize = clamp(pixels, least, 22.);
  vSoft = smoothstep(3., 12., pixels);
  vColor = color * uBright;
}
`;

export const pointsFragment = /* glsl */ `
varying vec3 vColor;
varying float vSoft;
void main() {
  float far = length(gl_PointCoord - .5) * 2.;
  float alpha = mix(smoothstep(1., .35, far), exp(-far * far * 3.5) * smoothstep(1., .7, far), vSoft);
  if (alpha < .004) discard;
  gl_FragColor = vec4(vColor * alpha, 1.);
}
`;

export const trailsVertex = /* glsl */ `
attribute vec4 from, to;
uniform float uTrails, uBorn, uBright;
uniform vec3 uSun;
varying vec4 vLine;
${shape}
${colors}
vec3 onPlanet(float latitude, float u) {
  float angle = (fract(u - uFlow) - .5) * 2. * PI;
  return vec3(sin(latitude), -cos(latitude) * cos(angle), cos(latitude) * sin(angle));
}
void main() {
  float t = position.x, seed = from.w, isUpright = to.z;
  float open = opened(from.z);
  float clock = uTime * mix(.10, .17, isUpright) * (.7 + seed * .6) + seed * 13.;
  float head = fract(clock) * 1.45;
  float behind = head - t;
  float alpha = step(0., behind) * exp(-behind * mix(7., 4., isUpright)) * smoothstep(1.45, 1.05, head);

  vec3 a = onPlanet(from.x, from.y), b = onPlanet(to.x, to.y);
  float angle = acos(clamp(dot(a, b), -1., 1.));
  vec3 arc = angle < .01 ? a : (a * sin((1. - t) * angle) + b * sin(t * angle)) / sin(angle);
  arc *= isUpright > .5 ? 1. + t * t * (.14 + .22 * seed) : 1.003 + sin(t * PI) * angle * .17;
  arc = uWorld * arc;

  vec3 color = heat(.2 + .5 * t + .25 * seed);
  vLine = vec4(color * alpha * uTrails * uBorn * uBright * 1.15, 1.);
  gl_Position = projectionMatrix * viewMatrix * vec4(arc, 1.);
}
`;

/** Lines for the time below the strands, and the edges of 16 bytes. */
export const guidesVertex = /* glsl */ `
attribute vec2 kind;
uniform float uTicks, uBox, uFlow;
varying vec4 vLine;
void main() {
  vec3 at = position;
  float alpha;
  if (kind.x < .5) {
    float w = 1. - fract(uFlow - kind.y);
    at.z = (w - .5) * ${LENGTH.toFixed(2)};
    alpha = uTicks * smoothstep(0., .3, w) * smoothstep(1., .985, w);
  } else {
    alpha = uBox * kind.y;
  }
  vLine = vec4(vec3(.48, .54, .86) * alpha, 1.);
  gl_Position = projectionMatrix * viewMatrix * vec4(at, 1.);
}
`;
/** The area below each series. It hides a part of what is behind it, so one sees which is in front. */
export const ridgesVertex = /* glsl */ `
attribute vec3 from;
uniform float uBlock, uBright;
varying vec3 vColor;
varying float vUp, vAlpha;
${shape}
${colors}
void main() {
  float strand = from.z, value = position.z;
  float open = opened(strand);
  float middle = fract(from.x - uFlow), w = middle + position.x - from.x;
  vec3 at = unrolled(from.y, w, strand, open);
  at.y += value * ${HEIGHT.toFixed(2)} * position.y * smoothstep(.2, 1., open);
  vUp = position.y;
  float age = 1. - middle;
  vAlpha = smoothstep(.25, .85, open) * smoothstep(0., .2, middle) * (1. - smoothstep(0., .25, uBlock)) * uBright;
  vColor = heat(value * .95) * (.75 + 1.1 * exp(-age * 30.));
  vec4 view = viewMatrix * vec4(at, 1.);
  vAlpha *= smoothstep(.3, 1.4, -view.z);
  gl_Position = projectionMatrix * view;
}
`;
export const ridgesFragment = /* glsl */ `
varying vec3 vColor;
varying float vUp, vAlpha;
void main() {
  float down = 1. - vUp;
  float line = smoothstep(1.8, .4, down / max(fwidth(vUp), .0001));
  float body = pow(vUp, 2.2);
  vec3 color = vColor * (body * .30 + line * .55);
  // Darker further down, and clear at the top, where its own points are.
  float cover = .80 * smoothstep(0., .25, down) * vAlpha;
  gl_FragColor = vec4(vec3(.0431, .0510, .1020) * cover + color * vAlpha, cover);
}
`;
export const lineFragment = /* glsl */ `
varying vec4 vLine;
void main() { gl_FragColor = vLine; }
`;

/** The dark body of the planet, which hides what is behind it, with the light of the star at its edge. */
export const bodyVertex = /* glsl */ `
varying vec3 vAt;
void main() {
  vec4 at = modelMatrix * vec4(position, 1.);
  vAt = at.xyz;
  gl_Position = projectionMatrix * viewMatrix * at;
}
`;
export const bodyFragment = /* glsl */ `
uniform vec3 uSun;
uniform float uPower, uBody;
varying vec3 vAt;
${colors}
void main() {
  vec3 normal = normalize(vAt), view = normalize(cameraPosition - vAt);
  float rim = pow(1. - max(dot(normal, view), 0.), 4.2);
  float toSun = dot(normal, uSun);
  float light = smoothstep(-.55, 1., toSun);
  vec3 color = vec3(.034, .042, .085) + heat(uPower * .9) * rim * light * (.16 + uPower * 1.1);
  color += vec3(.10, .13, .32) * rim * .5;
  color += heat(uPower) * pow(max(toSun, 0.), 1.5) * uPower * .10;
  gl_FragColor = vec4(mix(vec3(.0431, .0510, .1020), color, uBody) + grain(gl_FragCoord.xy) / 255., 1.);
}
`;
export const airFragment = /* glsl */ `
uniform vec3 uSun;
uniform float uPower, uBody;
varying vec3 vAt;
${colors}
void main() {
  // How close the line of sight comes to the planet.
  vec3 view = normalize(vAt - cameraPosition);
  vec3 closest = cameraPosition - view * dot(cameraPosition, view);
  float height = max(length(closest) - 1., 0.);
  float toSun = dot(normalize(closest), uSun);
  float light = smoothstep(-.75, .95, toSun);
  float air = exp(-height * 46.) * .55 + exp(-height * 13.) * .16;
  vec3 color = heat(uPower * .95) * light * light * (.22 + uPower * 1.5) + vec3(.16, .20, .52) * .30;
  gl_FragColor = vec4(color * air * uBody * smoothstep(.22, .12, height) + grain(gl_FragCoord.xy) / 400., 1.);
}
`;

export const starVertex = /* glsl */ `
uniform float uSpread;
varying vec2 vAt;
void main() {
  vAt = position.xy;
  vec4 view = viewMatrix * vec4(modelMatrix[3].xyz, 1.);
  view.xy += position.xy * uSpread;
  gl_Position = projectionMatrix * view;
}
`;
export const starFragment = /* glsl */ `
uniform float uPower, uShow, uTime;
varying vec2 vAt;
${colors}
void main() {
  float far = length(vAt);
  if (far > 1.) discard;
  float p = uPower;
  // A small white heart, a warm crown, and light that gets cooler further away.
  float heart = exp(-pow(far / (.010 + .016 * p), 2.)) * (.9 + p);
  float crown = exp(-far / (.018 + .045 * p)) * (.35 + 1.1 * p);
  float wide = exp(-far / (.06 + .15 * p)) * (.06 + .50 * p);
  float veil = pow(1. - far, 3.) * .16 * p;
  float angle = atan(vAt.y, vAt.x);
  float rays = .88 + .12 * sin(angle * 7. + uTime * .13) * sin(angle * 11. - uTime * .09);
  vec3 color = vec3(1., .96, .90) * heart
    + mix(vec3(.80, .80, 1.), vec3(1., .78, .52), p) * crown
    + heat(.22 + .50 * p) * wide * rays
    + heat(.10 + .36 * p) * veil;
  color *= smoothstep(1., .55, far);
  gl_FragColor = vec4(color * uShow + grain(gl_FragCoord.xy) / 300., 1.);
}
`;
