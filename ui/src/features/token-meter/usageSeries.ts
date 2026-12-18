import type { Provider } from "./ProviderLimitsPanel";

export type UsageGrouping = "device" | "tool";
type BucketTotals = {
  deviceTotals: Record<string, string>;
  sourceUsage: Partial<Record<Provider, { total: string }>>;
};

export function usageValue(bucket: BucketTotals, grouping: UsageGrouping, id: string) {
  return BigInt((grouping === "device" ? bucket.deviceTotals[id] : bucket.sourceUsage[id as Provider]?.total) ?? "0");
}

export function usageSeries<T extends { id: string }>(buckets: BucketTotals[], grouping: UsageGrouping, series: T[]) {
  return series.map((item) => ({
    ...item,
    total: buckets.reduce((sum, bucket) => sum + usageValue(bucket, grouping, item.id), 0n),
  })).filter((item) => grouping === "device" || item.total > 0n);
}

const nodeProcess = (globalThis as { process?: { argv: string[] } }).process;
if (nodeProcess?.argv[1]?.replace(/\\/g, "/").endsWith("/usageSeries.ts")) {
  const buckets: BucketTotals[] = [
    { deviceTotals: { mac: "9007199254740993" }, sourceUsage: { codex: { total: "9007199254740993" } } },
    { deviceTotals: { mac: "30" }, sourceUsage: { antigravity: { total: "30" } } },
    { deviceTotals: {}, sourceUsage: {} },
  ];
  const devices = usageSeries(buckets, "device", [{ id: "mac" }, { id: "pc" }]);
  const tools = usageSeries(buckets, "tool", [{ id: "codex" }, { id: "antigravity" }, { id: "claude" }]);
  if (devices.length !== 2 || devices[0].total !== 9007199254741023n || devices[1].total !== 0n
      || tools.length !== 2 || tools[0].total !== 9007199254740993n || tools[1].total !== 30n) {
    throw new Error("Usage groups must preserve exact counts and show configured devices.");
  }
}
