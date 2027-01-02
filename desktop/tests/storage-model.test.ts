import { expect, test, vi } from "vitest";
import {
  automaticTrashDays,
  trendDays,
  machineKey,
  entryActions,
  isPressure,
  isRecoverable,
  machinePhysicalUsage,
  readRootGroups,
  rootUsageComplete,
  requestCleanupPreview,
  sortGroups,
  type Entry,
  type Group,
  type Machine,
  type Policy,
  type Preview,
  type Root,
  type StorageCall,
} from "../src/storageModel";

const usage = { physical_bytes: 4096, logical_bytes: 128, file_count: 1 };
const categories = { managed: usage, unmanaged: usage, external: usage };
const root: Root = {
  path: "/fixture",
  role: "worker_work",
  usage,
  categories,
  disk: null,
  complete: true,
  omitted_entries: 0,
  errors: 0,
  skipped_active: 0,
  skipped_mounts: 0,
  entry_count: 22048,
  groups: [],
  next_offset: null,
};
const machine: Machine = {
  name: "Fixture Mac",
  role: "worker",
  client_id: "fixture-worker",
  categories,
  roots: [root],
  index: { indexed_at: 1234 },
  scan: { running: false, visited: 22048 },
  scan_requested: false,
};
const expired: Entry = {
  ...usage,
  category: "managed",
  path: "/fixture/expired",
  kind: "managed_workspace",
  state: "idle",
  cleanable: true,
  reason: "keep_expired",
  newest_mtime: 12,
  complete: true,
  marker: { keep: true },
};
const active: Entry = {
  ...expired,
  path: "/fixture/locked",
  state: "active",
  reason: "in_use",
  cleanable: false,
  complete: false,
  logical_bytes: 0,
  physical_bytes: 0,
  file_count: 0,
};
const group = (project: string, entries: Entry[]): Group => ({
  project,
  workspace: null,
  entries,
});

test("workspace totals distinguish unmeasured, partial and measured zero", () => {
  const measuredZero = { ...expired, physical_bytes: 0 };
  const groups = sortGroups(
    [
      group("Unmeasured", [active]),
      group("Partial", [active, expired]),
      group("Empty", [measuredZero]),
    ],
    "all",
    "",
    "physical",
  );
  expect(
    groups.map(({ project, physical, recoverable, complete }) => ({
      project,
      physical,
      recoverable,
      complete,
    })),
  ).toEqual([
    { project: "Partial", physical: 4096, recoverable: 4096, complete: false },
    { project: "Empty", physical: 0, recoverable: 0, complete: true },
    { project: "Unmeasured", physical: 0, recoverable: 0, complete: false },
  ]);
  expect(
    sortGroups(
      [group("Partial", [active, expired])],
      "all",
      " EXPIRED ",
      "physical",
    )[0]?.complete,
  ).toBe(true);
  expect(
    sortGroups([group("Empty after cleanup", [])], "all", "", "physical"),
  ).toEqual([]);
});

test("estimates exclude protected entries and sort independently of total usage", () => {
  const expiring = {
    ...expired,
    state: "pending_reclaim",
    reason: "keep_notice",
    physical_bytes: 16384,
    cleanable: false,
  };
  expect(
    sortGroups(
      [group("Expiring", [expiring]), group("Expired", [expired])],
      "managed",
      "",
      "recoverable",
    ).map(({ project, recoverable }) => [project, recoverable]),
  ).toEqual([
    ["Expired", 4096],
    ["Expiring", 0],
  ]);
  expect(isRecoverable(expiring)).toBe(false);
  expect(isRecoverable(expired)).toBe(true);
});

test.each<Partial<Entry>>([
  { state: "active" },
  { complete: false },
  { pinned: true },
  { reason: "invalid_management_marker" },
  { category: "unmanaged" },
  { state: "pending_reclaim", reason: "keep_notice", cleanable: false },
])("does not offer cleanup for protected entries (%j)", (overrides) => {
  expect(entryActions({ ...expired, ...overrides }, root).canPreview).toBe(
    false,
  );
  expect(entryActions(expired, root).canPreview).toBe(true);
});

test("requests a dry-run and returns the reviewed token without executing cleanup", async () => {
  const preview: Preview = {
    path: expired.path,
    bytes: 4096,
    rule: "keep_expired",
    protected: false,
    confirm: "reviewed-token",
  };
  const call = vi.fn().mockResolvedValue({ dry_run: true, items: [preview] });
  expect(await requestCleanupPreview(call as StorageCall, expired)).toEqual({
    preview,
    args: { path: expired.path, confirm: "reviewed-token" },
  });
  expect(call.mock.calls).toEqual([["storage.clean", { path: expired.path }]]);
  for (const changes of [{ protected: true }, { confirm: null }]) {
    call.mockResolvedValueOnce({
      dry_run: true,
      items: [{ ...preview, ...changes }],
    });
    expect(
      (await requestCleanupPreview(call as StorageCall, expired)).args,
    ).toBeNull();
  }
  for (const invalid of [
    { dry_run: false, items: [preview] },
    { dry_run: true, items: [] },
    { dry_run: true, items: [{ ...preview, path: "/different" }] },
  ]) {
    call.mockResolvedValueOnce(invalid);
    await expect(
      requestCleanupPreview(call as StorageCall, expired),
    ).rejects.toThrow();
  }
});

test("combines every page of a large indexed workspace and finds its final entry", async () => {
  const entries = Array.from({ length: root.entry_count }, (_, i) => ({
    ...expired,
    path: `/fixture/item-${i}`,
  }));
  const call = vi.fn(
    async (_action: string, { offset }: { offset: number }) => ({
      groups: [group("Large workspace", entries.slice(offset, offset + 1200))],
      next_offset: offset + 1200 < entries.length ? offset + 1200 : null,
    }),
  );
  const groups = await readRootGroups(
    call as StorageCall,
    "/fixture.sock",
    machine,
    root,
    () => false,
  );
  expect(groups).toHaveLength(1);
  expect(groups[0]?.entries).toHaveLength(22048);
  expect(
    sortGroups(groups, "managed", "item-22047", "physical")[0]?.entries,
  ).toEqual(entries.slice(-1));
  expect(call.mock.calls.at(-1)).toEqual([
    "storage.root_page",
    {
      root: root.path,
      offset: 21600,
      indexed_at: 1234,
      client_id: "fixture-worker",
    },
    "/fixture.sock",
  ]);
});

test("rejects unusable pagination and drops a canceled response", async () => {
  const invalid = vi
    .fn()
    .mockResolvedValue({ groups: [], next_offset: root.entry_count });
  await expect(
    readRootGroups(
      invalid as StorageCall,
      undefined,
      machine,
      root,
      () => false,
    ),
  ).rejects.toThrow();
  const stalled = vi.fn().mockResolvedValue({ groups: [], next_offset: 0 });
  await expect(
    readRootGroups(
      stalled as StorageCall,
      undefined,
      machine,
      root,
      () => false,
    ),
  ).rejects.toThrow();

  let canceled = false;
  const stale = vi.fn(async () => {
    canceled = true;
    return { groups: [group("Old result", [expired])], next_offset: 1200 };
  });
  expect(
    await readRootGroups(
      stale as StorageCall,
      undefined,
      machine,
      root,
      () => canceled,
    ),
  ).toEqual([]);
  expect(stale).toHaveBeenCalledTimes(1);
});

test("uses the larger configured disk pressure threshold", () => {
  const GiB = 1024 ** 3;
  const disk = { total_bytes: 100 * GiB, available_bytes: 18 * GiB };
  const policy = { pressure_percent: 15, pressure_gib: 20 } as Policy;
  expect(isPressure(disk, policy)).toBe(true);
  expect(isPressure(disk, { ...policy, pressure_gib: 10 })).toBe(false);
  expect(
    isPressure(disk, { ...policy, pressure_percent: 25, pressure_gib: 10 }),
  ).toBe(true);
  expect(isPressure({ ...disk, available_bytes: 20 * GiB }, policy)).toBe(
    false,
  );
  expect(isPressure(null, policy)).toBeNull();
});

test("trash retention follows the effective automatic setting and duration", () => {
  const defaults = { automatic: true, trash_days: 7 };
  expect(automaticTrashDays(defaults)).toBe(7);
  expect(automaticTrashDays({ ...defaults, trash_days: 3 })).toBe(3);
  expect(automaticTrashDays({ ...defaults, trash_days: 0 })).toBeNull();
  expect(automaticTrashDays({ ...defaults, automatic: false })).toBeNull();
  expect(automaticTrashDays(undefined)).toBeNull();
});

test("machine usage reflects whether its root reports have counted all entries", () => {
  expect(rootUsageComplete(root)).toBe(true);
  expect(rootUsageComplete({ ...root, omitted_entries: 1 })).toBe(false);
  expect(machinePhysicalUsage(machine)).toEqual({
    bytes: 12288,
    complete: true,
  });
  expect(
    machinePhysicalUsage({
      ...machine,
      roots: [root, { ...root, complete: false }],
    }),
  ).toEqual({ bytes: 12288, complete: false });
  const zero = { physical_bytes: 0, logical_bytes: 0, file_count: 0 };
  const empty = {
    ...machine,
    categories: {
      ...categories,
      managed: zero,
      unmanaged: zero,
      external: zero,
    },
  };
  expect(machinePhysicalUsage(empty)).toEqual({ bytes: 0, complete: true });
  expect(
    machinePhysicalUsage({ ...empty, index: { indexed_at: null } }),
  ).toEqual({ bytes: 0, complete: false });
});

test("UTC trends keep only the latest observation per date and leave gaps", () => {
  const day = 86_400_000;
  const { days, byDay, malformed } = trendDays(
    [
      { indexed_at: day * 10, used: 1 },
      { indexed_at: day * 11, used: 2, incomplete: true },
      { indexed_at: day * 40 + 1, used: 4 },
      { indexed_at: day * 40, used: 3 },
    ],
    day * 40 + 5,
  );
  expect(malformed).toBe(false);
  expect(days).toHaveLength(30);
  expect(byDay.size).toBe(2);
  expect(byDay.get(11)?.incomplete).toBe(true);
  expect(byDay.get(12)).toBeUndefined();
  expect(byDay.get(40)?.used).toBe(4);
  expect(trendDays([{ indexed_at: 1, used: -1 }], day).malformed).toBe(true);
});

test("identical machine identifiers from different profiles have distinct detail and history keys", () => {
  const row = { role: "worker", client_id: "same" } as Machine;
  expect(machineKey({ ...row, source: "paired:primary" })).not.toBe(
    machineKey({ ...row, source: "paired:secondary" }),
  );
});
