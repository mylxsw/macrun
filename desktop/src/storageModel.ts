import { tr } from "./i18n.mjs";
import { bytes } from "./Performance";

export type Usage = {
  logical_bytes: number;
  physical_bytes: number;
  file_count: number;
};
export type Category = "managed" | "unmanaged" | "external";
export type Categories = Record<Category, Usage>;
export type Entry = Usage & {
  path: string;
  kind: string;
  state: string;
  newest_mtime: number | null;
  category: Category;
  cleanable: boolean;
  reason: string;
  complete: boolean;
  pinned?: boolean;
  marker?: { keep: boolean } | null;
};
export type Group = {
  project: string | null;
  workspace: string | null;
  entries: Entry[];
};
export type Root = {
  missing?: boolean;
  recoverable?: number;
  path: string;
  role: string;
  usage: Usage;
  categories: Categories;
  disk: { available_bytes: number; total_bytes: number } | null;
  entry_count: number;
  complete: boolean;
  omitted_entries: number;
  errors: number;
  skipped_active: number;
  skipped_mounts: number;
  groups: Group[];
  next_offset: number | null;
};
export type Sample = { indexed_at: number; used: number; incomplete?: boolean };
export type Machine = {
  source?: string;
  stale?: string;
  trend?: Sample[];
  trend_error?: boolean;
  summary?: Omit<StorageSummary, "indexed_at">;
  name: string;
  role: string;
  client_id?: string;
  categories: Categories;
  roots: Root[];
  index: { indexed_at: number | null };
  scan: { running: boolean; visited: number; error?: string | null };
  scan_requested: boolean;
};
export type Report = {
  machines: Machine[];
  errors: { client_id: string; code: string }[];
};
export type StorageSummary = {
  used: number;
  recoverable: number;
  cleanable_entries: number;
  indexed_at: number;
};
export type Totals = StorageSummary & { roots: Record<string, number> };
export type Preview = {
  path: string;
  bytes: number;
  rule: string;
  protected: boolean;
  confirm: string | null;
};
export type TrashItem = {
  id: string;
  path: string;
  bytes: number;
  moved_at: number;
  rule: string;
};
export type TrashPage = {
  items: TrashItem[];
  next_offset: number | null;
  errors: { root: string; error: string }[];
};
export type AuditPage = {
  entries: {
    id: number;
    at: number;
    actor: string;
    action: string;
    path: string | null;
    rule: string;
    reclaimed_bytes: number;
    bytes: number;
    result: string;
    detail: string | null;
  }[];
  root: string;
  roots: string[];
  next_before: number | null;
};
export type Policy = Record<PolicyNumber, number> & {
  automatic: boolean;
  allow_request_replay: boolean;
};
export type PolicyNumber =
  | "keep_notice_days"
  | "keep_expiry_days"
  | "archive_days"
  | "adopted_days"
  | "trash_days"
  | "tombstone_days"
  | "mirror_days"
  | "log_max_mib"
  | "log_copies"
  | "pressure_percent"
  | "pressure_gib";
export type PolicyReply = {
  policy: Policy;
  watch_roots: string[];
  effective_tombstone_days: number;
};
export type StorageCall = <T>(
  action: string,
  args?: Record<string, unknown>,
  socket?: string,
) => Promise<T>;

export const categories: Category[] = ["managed", "unmanaged", "external"];
export const categoryLabel = (category: Category) =>
  ({
    managed: tr("受管"),
    unmanaged: tr("未纳管"),
    external: tr("外部"),
  })[category];
export const rootLabel = (role: string) =>
  ({
    worker_work: tr("执行器工作目录"),
    worker_data: tr("执行器数据"),
    server_work: tr("服务器工作目录"),
    server_data: tr("服务器数据"),
    desktop_data: tr("桌面数据"),
    external: tr("额外只读根"),
  })[role] ?? role;
export const stateLabel = (state: string) =>
  ({
    active: tr("运行中"),
    held: tr("保留"),
    idle: tr("闲置"),
    unmanaged: tr("未纳管"),
    pending_reclaim: tr("即将到期"),
    cleanable: tr("可清理"),
  })[state] ?? state;
export const machineKey = (machine: Machine) =>
  JSON.stringify([
    machine.role,
    machine.client_id ?? null,
    ...(machine.source ? [machine.source] : []),
  ]);
export const groupKey = (group: Group) =>
  JSON.stringify([group.project, group.workspace]);
export const pathName = (path: string) => path.split("/").pop() || path;
export const groupLabel = (group: Group) =>
  group.project ?? (group.workspace ? pathName(group.workspace) : tr("未分类"));

const reasonLabels: Record<string, () => string> = {
  in_use: () => tr("目录正在使用或被锁定"),
  active_directory: () => tr("目录正在使用或租约仍有效"),
  pinned: () => tr("条目已固定"),
  unmanaged: () => tr("目录尚未采纳"),
  unmanaged_project: () => tr("目录尚未采纳"),
  unmanaged_path: () => tr("目录尚未采纳"),
  external_read_only: () => tr("外部目录默认只读"),
  kept_workspace: () => tr("保留工作区尚未到期"),
  keep_notice: () => tr("保留期限即将到期，暂受保护"),
  keep_expired: () => tr("工作区保留期限已过"),
  scratch_retention: () => tr("临时工作区尚未到期"),
  scratch_expired: () => tr("临时工作区已到期"),
  workspace_retention_elapsed: () => tr("临时工作区已到期"),
  workspace_retention_protected: () => tr("临时工作区尚未到期"),
  archive_ownership_unverified: () => tr("归档尚未采纳"),
  archive_retention: () => tr("归档尚未到期"),
  archive_expired: () => tr("归档已到期"),
  historical_archive: () => tr("历史归档受自动清理保护"),
  adopted_retention: () => tr("采纳目录尚未到期"),
  adopted_expired: () => tr("采纳目录已到期"),
  mirror_retention: () => tr("镜像状态尚未到期"),
  mirror_referenced_or_unverified: () => tr("镜像仍被引用或归属未确认"),
  mirror_reference_unverified: () => tr("镜像归属未确认"),
  orphan_mirror_expired: () => tr("未引用的镜像状态已到期"),
  incomplete_scan: () => tr("扫描结果不完整"),
  unknown_idle_time: () => tr("闲置时间未知"),
  unavailable: () => tr("目录目前不可访问"),
  invalid_management_marker: () => tr("目录管理标记无效"),
  missing_or_invalid_workspace_marker: () => tr("工作区标记缺失或无效"),
  missing_or_invalid_task_record: () => tr("任务记录缺失或无效"),
  invalid_snapshot_directory: () => tr("快照目录无效"),
  different_filesystem: () => tr("目录位于另一文件系统"),
  task_retention_policy: () => tr("随任务保留策略清理"),
  retained_with_task: () => tr("随任务记录保留"),
  task_retention_protected: () => tr("任务记录尚在保留期"),
  task_retention_elapsed: () => tr("任务记录已到期"),
  deduplication_policy: () => tr("受请求去重策略保护"),
  no_existing_cleanup_policy: () => tr("该条目没有清理规则"),
  explicit_task: () => tr("手动清理任务记录"),
  manual_archive: () => tr("手动清理归档"),
  manual_adopted: () => tr("手动清理采纳目录"),
  explicit_management: () => tr("手动管理"),
  policy_update: () => tr("更新存储策略"),
  restore_original: () => tr("恢复至原位置"),
  manual_purge: () => tr("手动清空回收站"),
  disk_pressure: () => tr("磁盘压力守卫"),
  trash_expired: () => tr("回收站保留期已过"),
};
export const reasonLabel = (reason: string) =>
  (reasonLabels[reason] ?? (() => reason))();
export const isRecoverable = (entry: Entry) =>
  entry.category === "managed" &&
  entry.cleanable &&
  entry.complete &&
  !entry.pinned &&
  entry.state !== "active";

export function entryActions(entry: Entry, root: Root) {
  const protectedEntry =
    entry.state === "active" ||
    !entry.complete ||
    ["in_use", "active_directory", "invalid_management_marker"].includes(
      entry.reason,
    );
  const prefix = root.path.endsWith("/") ? root.path : root.path + "/";
  const relative = entry.path.startsWith(prefix)
    ? entry.path.slice(prefix.length)
    : "";
  const topLevel =
    !!relative &&
    !relative.includes("/") &&
    ![".macrun", ".macrun-storage", ".macrun-trash"].includes(relative);
  const scratch = entry.kind === "managed_workspace" && !!entry.marker;
  const archive =
    root.role === "desktop_data" && /^recovered\/[^/]+$/.test(relative);
  const adoptable =
    archive ||
    (topLevel &&
      ["worker_work", "server_work", "external"].includes(root.role));
  const adopted =
    adoptable &&
    entry.category === "managed" &&
    entry.pinned !== undefined &&
    entry.reason !== "archive_ownership_unverified";
  const canPreview =
    !protectedEntry &&
    !entry.pinned &&
    entry.category === "managed" &&
    (isRecoverable(entry) || adopted);
  return {
    canPreview,
    adopt:
      !protectedEntry &&
      adoptable &&
      !scratch &&
      (!adopted || entry.reason === "historical_archive"),
    release: !protectedEntry && (adopted || (scratch && !!entry.marker?.keep)),
    pin: !protectedEntry && (scratch || archive || adopted),
    scratch,
  };
}

export function confirmClean(entry: Entry, preview: Preview | undefined) {
  if (
    !preview ||
    preview.path !== entry.path ||
    preview.protected ||
    !preview.confirm
  )
    return null;
  return { path: entry.path, confirm: preview.confirm };
}

export async function requestCleanupPreview(call: StorageCall, entry: Entry) {
  const result = await call<{ dry_run: boolean; items: Preview[] }>(
    "storage.clean",
    { path: entry.path },
  );
  if (
    !result.dry_run ||
    result.items.length !== 1 ||
    result.items[0].path !== entry.path
  )
    throw Error(tr("未收到有效的清理预览"));
  const preview = result.items[0];
  return { preview, args: confirmClean(entry, preview) };
}

export async function readRootGroups(
  call: StorageCall,
  socket: string | undefined,
  machine: Machine,
  root: Root,
  aborted: () => boolean,
) {
  const groups = new Map<string, Group>();
  let offset = 0;
  while (!aborted()) {
    const page = await call<Pick<Root, "groups" | "next_offset">>(
      "storage.root_page",
      {
        root: root.path,
        indexed_at: machine.index.indexed_at,
        offset,
        ...(machine.client_id ? { client_id: machine.client_id } : {}),
      },
      socket,
    );
    if (aborted()) break;
    for (const group of page.groups) {
      const key = groupKey(group);
      const existing = groups.get(key);
      if (existing) existing.entries.push(...group.entries);
      else groups.set(key, { ...group, entries: [...group.entries] });
    }
    if (page.next_offset == null) break;
    if (page.next_offset <= offset || page.next_offset >= root.entry_count)
      throw Error(tr("根目录报告不可用"));
    offset = page.next_offset;
  }
  return Array.from(groups.values());
}

export function sortGroups(
  groups: Group[],
  category: Category | "all",
  query: string,
  sort: "physical" | "recoverable",
) {
  const needle = query.trim().toLocaleLowerCase();
  return groups
    .map((group) => {
      const groupMatches = groupLabel(group)
        .toLocaleLowerCase()
        .includes(needle);
      const entries = group.entries.filter(
        (entry) =>
          (category === "all" || entry.category === category) &&
          (groupMatches || entry.path.toLocaleLowerCase().includes(needle)),
      );
      const physical = entries.reduce(
        (sum, entry) => sum + entry.physical_bytes,
        0,
      );
      const recoverable = entries.reduce(
        (sum, entry) => sum + (isRecoverable(entry) ? entry.physical_bytes : 0),
        0,
      );
      return {
        ...group,
        entries,
        physical,
        recoverable,
        complete: entries.every((entry) => entry.complete),
      };
    })
    .filter((group) => group.entries.length)
    .sort(
      (a, b) => b[sort] - a[sort] || groupLabel(a).localeCompare(groupLabel(b)),
    );
}

export const rootUsageComplete = (root: Root) =>
  root.complete && !root.missing && root.omitted_entries === 0;

export function machinePhysicalUsage(machine: Machine) {
  return {
    bytes: categories.reduce(
      (total, category) => total + machine.categories[category].physical_bytes,
      0,
    ),
    complete:
      machine.index.indexed_at != null &&
      machine.roots.every(rootUsageComplete),
  };
}

export function automaticTrashDays(
  policy?: Pick<Policy, "automatic" | "trash_days">,
) {
  return policy?.automatic && policy.trash_days > 0 ? policy.trash_days : null;
}

export function isPressure(disk: Root["disk"], policy?: Policy) {
  if (!disk || !policy) return null;
  return (
    disk.available_bytes <
    Math.max(
      policy.pressure_gib * 1024 ** 3,
      Math.ceil((disk.total_bytes * policy.pressure_percent) / 100),
    )
  );
}

export function trayStorageLabel(
  totals?: StorageSummary | null,
  available = false,
) {
  return totals
    ? tr(
        "{0} 占用 · {1} 可回收 · {2} 项可清理",
        bytes(totals.used),
        bytes(totals.recoverable),
        totals.cleanable_entries,
      )
    : available
      ? tr("正在统计存储…")
      : tr("查看存储");
}

// The on-disk cutoff is rolling. The chart always spans today and the
// preceding 29 UTC dates, including days without an observation.
export function trendDays(points: Sample[] | undefined, now: number) {
  const today = Math.floor(now / 86_400_000);
  const days = Array.from({ length: 30 }, (_, i) => today - 29 + i);
  const byDay = new Map<number, Sample>();
  if (!Array.isArray(points)) return { days, byDay, malformed: true };
  for (const p of points) {
    if (
      !p ||
      !Number.isFinite(p.indexed_at) ||
      !Number.isFinite(p.used) ||
      p.used < 0
    )
      return { days, byDay, malformed: true };
    const day = Math.floor(p.indexed_at / 86_400_000);
    if (day < days[0] || day > today) continue;
    const current = byDay.get(day);
    if (!current || p.indexed_at > current.indexed_at) byDay.set(day, p);
  }
  return { days, byDay, malformed: false };
}
