import { useId, type SVGProps } from "react";

const paths = {
  overview: "M3 12.500h3l2.500-7 3.500 9 2-5h3",
  explore: "M3.500 16.500v-13M3.500 16.500h13M6.500 12.500l3-4 2.500 2 4-5.500",
  query: "M4 6l3.500 4L4 14M10 14h6",
  dashboards:
    "M3.500 3.500h6v7h-6zM12.500 3.500h4v4h-4zM12.500 10.500h4v6h-4zM3.500 13.500h6v3h-6z",
  save: "M6 3.500h8v13l-4-3-4 3z",
  file: "M5 3.500h6.500L15 7v9.500H5zM11.500 3.500V7H15M10 14V9.500M8 11.500l2-2 2 2",
  more: "M5 10h.010M10 10h.010M15 10h.010",
  connect:
    "M8 12l4-4M7 9.500 5 11.500a2.500 2.500 0 0 0 3.500 3.500l2-2M13 10.500l2-2a2.500 2.500 0 0 0-3.500-3.500l-2 2",
  settings: "M4 6h7M15 6h1M4 14h1M9 14h7M13 4v4M7 12v4",
  plus: "M10 4.500v11M4.500 10h11",
  check: "M4.500 10.500l3.500 3.500 7.500-8",
  copy: "M7.500 7.500h8v8h-8zM12.500 7.500v-3h-8v8h3",
  close: "M5.500 5.500l9 9M14.500 5.500l-9 9",
  down: "M6 8l4 4 4-4",
  right: "M8 5.500l4.500 4.500L8 14.500",
  arrow: "M4 10h12M11 5l5 5-5 5",
  up: "M10 16V4M5 9l5-5 5 5",
  people: "M8 4a2.500 2.500 0 1 0 0 5 2.500 2.500 0 0 0 0-5M3 16c0-2.800 2.200-4.500 5-4.500s5 1.700 5 4.500M12.500 4.300a2.500 2.500 0 0 1 0 4.400M14.500 11.900c1.600.600 2.500 2 2.500 4.100",
  key: "M8.500 11.500a3.500 3.500 0 1 1 1-1L16 4M13.500 6.500l2 2",
  trash: "M4.500 6h11M8 6V4h4v2M6 6l.700 10h6.600L14 6",
  sun: "M10 7a3 3 0 1 0 0 6 3 3 0 0 0 0-6M10 3v1M10 16v1M3 10h1M16 10h1M5 5l.700.700M14.300 14.300l.700.700M15 5l-.700.700M5.700 14.300 5 15",
  moon: "M16 12A6.500 6.500 0 0 1 8 4a6.500 6.500 0 1 0 8 8z",
  search: "M9 4a5 5 0 1 0 0 10A5 5 0 0 0 9 4M12.700 12.700 16.500 16.500",
  table: "M3.500 4.500h13v11h-13zM3.500 8.500h13M8.500 8.500v7",
  data: "M4 5.500c0-1.100 2.700-2 6-2s6 .900 6 2-2.700 2-6 2-6-.900-6-2M4 5.500v9c0 1.100 2.700 2 6 2s6-.900 6-2v-9M4 10c0 1.100 2.700 2 6 2s6-.900 6-2",
  assistant:
    "M10 3.500l1.700 4.800 4.800 1.700-4.800 1.700L10 16.500l-1.700-4.800L3.500 10l4.800-1.700z",
  pause: "M7.500 5v10M12.500 5v10",
  warning: "M10 4 3 16h14zM10 8.500v3.500M10 13.800v.200",
  stop: "M6 6h8v8H6z",
  play: "M7 5l8 5-8 5z",
  out: "M12 5V4H4v12h8v-1M8 10h9M14 7l3 3-3 3",
  book: "M10 6C8 4.500 5.500 4.500 3.500 5v10c2-.500 4.500-.500 6.500 1 2-1.500 4.500-1.500 6.500-1V5C14.500 4.500 12 4.500 10 6zM10 6v10",
  clock: "M10 3.500a6.500 6.500 0 1 0 0 13 6.500 6.500 0 0 0 0-13M10 6.500V10l2.500 1.500",
  menu: "M3.500 6h13M3.500 10h13M3.500 14h13",
  mic: "M10 3.500a2.500 2.500 0 0 0-2.500 2.500v4a2.500 2.500 0 0 0 5 0V6A2.500 2.500 0 0 0 10 3.500M5.500 9.500a4.500 4.500 0 0 0 9 0M10 14v2.500",
  bell: "M6 13.500V9a4 4 0 0 1 8 0v4.500l1.500 1.500h-11zM8.500 16.500a1.500 1.500 0 0 0 3 0",
  help: "M10 3.500a6.500 6.500 0 1 0 0 13 6.500 6.500 0 0 0 0-13M8 8a2 2 0 1 1 2.800 1.800c-.500.300-.800.700-.800 1.200v.500M10 13.800v.200",
  bars: "M4 16.500V10M8 16.500V5M12 16.500v-7M16 16.500V8",
  sidebar: "M3.500 4.500h13v11h-13zM8 4.500v11",
  refresh: "M15.700 8.500a6 6 0 1 0 .100 2.700M16 4.500v4h-4",
  outside: "M8 5h7v7M15 5l-9 9",
} as const;

export type IconName = keyof typeof paths;

export function Icon({
  name,
  size = 18,
  ...rest
}: { name: IconName; size?: number } & SVGProps<SVGSVGElement>) {
  return (
    <svg
      viewBox="0 0 20 20"
      width={size}
      height={size}
      fill="none"
      stroke="currentColor"
      strokeWidth={1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden
      className="shrink-0"
      {...rest}
    >
      <path d={paths[name]} />
    </svg>
  );
}

export function GithubMark({ size = 18 }: { size?: number }) {
  return (
    <svg
      viewBox="0 0 16 16"
      width={size}
      height={size}
      fill="currentColor"
      aria-hidden
      className="shrink-0"
    >
      <path d="M8 0C3.580 0 0 3.580 0 8c0 3.540 2.290 6.530 5.470 7.590.400.070.550-.170.550-.380 0-.190-.010-.820-.010-1.490-2.010.370-2.530-.490-2.690-.940-.090-.230-.480-.940-.820-1.130-.280-.150-.680-.520-.010-.530.630-.010 1.080.580 1.230.820.720 1.210 1.870.870 2.330.660.070-.520.280-.870.510-1.070-1.780-.200-3.640-.890-3.640-3.950 0-.870.310-1.590.820-2.150-.080-.200-.360-1.020.080-2.120 0 0 .670-.210 2.200.820.640-.180 1.320-.270 2-.270s1.360.090 2 .270c1.530-1.040 2.200-.820 2.200-.820.440 1.100.160 1.920.080 2.120.510.560.820 1.270.820 2.150 0 3.070-1.870 3.750-3.650 3.950.290.250.540.730.540 1.480 0 1.070-.010 1.930-.010 2.200 0 .210.150.460.550.380A8.010 8.010 0 0 0 16 8c0-4.420-3.580-8-8-8z" />
    </svg>
  );
}

/** The light curve of a nova: quiet, a sudden rise, and a slow fall. */
export function Logo({ size = 24 }: { size?: number }) {
  const id = useId();
  return (
    <svg
      viewBox="2 4 28 22"
      width={size * 1.27}
      height={size}
      fill="none"
      aria-hidden
      className="shrink-0"
    >
      <defs>
        <linearGradient
          id={id}
          x1="3"
          y1="24"
          x2="29"
          y2="12"
          gradientUnits="userSpaceOnUse"
        >
          <stop stopColor="#6f7dff" />
          <stop offset=".6" stopColor="#e0609b" />
          <stop offset="1" stopColor="#ffa24d" />
        </linearGradient>
      </defs>
      <path
        d="M4 23h7.500c2.600 0 3.200-2 4-6.500C16.300 11.500 17 7 18.500 7s1.700 4.500 3 8.500S25 22 28 22.500"
        stroke={`url(#${id})`}
        strokeWidth="2.800"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export const Wordmark = () => (
  <span className="inline-flex items-center gap-2">
    <Logo size={20} />
    <span className="title text-[19px]">Nova</span>
  </span>
);
