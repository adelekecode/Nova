/** Measured by the project itself. README.md of the repository says how. */
export const SIZES = [["As plain numbers", 16], ["Prices", 6.8], ["Sensor readings", 4.1], ["Server metrics", 2.9]] as const;

/** One square for each byte of a reading, and how many of the 16 are needed. */
export function Bytes() {
  return (
    <dl className="space-y-7 md:space-y-4">
      {SIZES.map(([name, size], index) => (
        <div key={name} className="grid grid-cols-[1fr_auto] items-center gap-x-6 gap-y-2 md:grid-cols-[10rem_minmax(0,1fr)_7rem]">
          <dt className="font-semibold">{name}</dt>
          <dd className="figures order-1 text-right md:order-2"><span className="title text-2xl">{size}</span> <span className="text-sm text-muted">bytes</span></dd>
          <dd aria-hidden className="order-2 col-span-2 grid grid-cols-16 gap-[3px] sm:gap-1.5 md:order-1 md:col-span-1">
            {Array.from({ length: 16 }, (_, byte) => {
              const used = Math.min(Math.max(size - byte, 0), 1) * 100;
              const color = index ? "var(--accent)" : "var(--faint)";
              return <span key={byte} className="h-7 rounded-[3px] sm:h-10" style={{ background: `linear-gradient(90deg, ${color} ${used}%, var(--line) ${used}%)` }} />;
            })}
          </dd>
        </div>
      ))}
    </dl>
  );
}
