import { ChevronDown, ChevronRight, Search } from "lucide-react";
import { useDeferredValue, useEffect, useMemo, useState } from "react";
import { tr } from "./i18n.mjs";
import { bytes } from "./Performance";
import {
  categories,
  categoryLabel,
  entryActions,
  groupKey,
  groupLabel,
  isPressure,
  isRecoverable,
  pathName,
  reasonLabel,
  sortGroups,
  stateLabel,
  type Category,
  type Entry,
  type Group,
  type Machine,
  type Policy,
  type Root,
  type StorageCall,
  type Totals,
} from "./storageModel";
import {
  count,
  date,
  Feedback,
  Pager,
  pageSize,
  physicalUsage,
  UsageText,
  type Resource,
} from "./storageViews";

function readHistory(): Record<string, Totals[]> {
  try {
    const value: unknown = JSON.parse(
      localStorage.getItem("macrun.storage.history") ?? "{}",
    );
    if (!value || typeof value !== "object" || Array.isArray(value)) return {};
    return Object.fromEntries(
      Object.entries(value)
        .filter(([, samples]) => Array.isArray(samples))
        .map(([key, samples]) => [
          key,
          samples.filter(
            (sample: Totals) =>
              sample &&
              Number.isFinite(sample.indexed_at) &&
              Number.isFinite(sample.used),
          ),
        ]),
    );
  } catch {
    return {};
  }
}
const dayMs = 86_400_000;
export function Trend({ id, totals }: { id: string; totals?: Totals }) {
  const [history, setHistory] = useState(readHistory);
  useEffect(() => {
    if (!totals) return;
    const current = readHistory();
    const day = Math.floor(totals.indexed_at / dayMs);
    const recent: Record<string, Totals[]> = {};
    for (const [key, samples] of Object.entries(current)) {
      const fresh = samples.filter(
        (sample) => Date.now() - sample.indexed_at < 30 * dayMs,
      );
      if (fresh.length) recent[key] = fresh;
    }
    recent[id] = [
      ...(recent[id] ?? []).filter(
        (sample: Totals) => Math.floor(sample.indexed_at / dayMs) !== day,
      ),
      totals,
    ].sort((a, b) => a.indexed_at - b.indexed_at);
    setHistory(recent);
    try {
      localStorage.setItem("macrun.storage.history", JSON.stringify(recent));
    } catch {
      /* Current samples can still be shown. */
    }
  }, [id, totals]);
  const samples = (history[id] ?? []).filter(
    (sample) => Date.now() - sample.indexed_at < 30 * dayMs,
  );
  if (!samples.length) return null;
  const max = Math.max(1, ...samples.map((sample) => sample.used));
  const first = samples[0],
    last = samples[samples.length - 1];
  return (
    <details className="storage-trend">
      <summary>{tr("近 30 天占用趋势")}</summary>
      <p>{tr("按此应用读取报告的日期记录。")}</p>
      <div className="storage-bars" aria-hidden="true">
        {samples.map((sample) => (
          <span
            key={sample.indexed_at}
            title={tr("{0}：{1}", date(sample.indexed_at), bytes(sample.used))}
            style={{ height: Math.max(4, (sample.used / max) * 100) + "%" }}
          />
        ))}
      </div>
      <div className="storage-trend-range">
        <span>
          {date(first.indexed_at)} · {bytes(first.used)}
        </span>
        {first !== last && (
          <span>
            {date(last.indexed_at)} · {bytes(last.used)}
          </span>
        )}
      </div>
    </details>
  );
}

export function MachineSummary({
  machine,
  totals,
  policy,
  openRecoverable,
  retryTotals,
}: {
  machine: Machine;
  totals: Resource<Totals>;
  policy?: Policy;
  openRecoverable?: () => void;
  retryTotals: () => void;
}) {
  const roots = machine.roots.filter((root) => root.disk);
  const pressure = roots.some((root) => isPressure(root.disk, policy));
  const lowest = roots.reduce<Root | null>(
    (low, root) =>
      !low || root.disk!.available_bytes < low.disk!.available_bytes
        ? root
        : low,
    null,
  );
  const physical = categories.reduce(
    (sum, category) => sum + machine.categories[category].physical_bytes,
    0,
  );
  const logical = categories.reduce(
    (sum, category) => sum + machine.categories[category].logical_bytes,
    0,
  );
  return (
    <section className="storage-meter">
      <div className="storage-metrics">
        <div>
          <span>{tr("物理占用")}</span>
          <strong>{bytes(physical)}</strong>
          <small>{tr("{0} 逻辑占用", bytes(logical))}</small>
        </div>
        <div>
          <span>{tr("可回收估算")}</span>
          {openRecoverable && totals.value ? (
            <button
              className="storage-metric-link link"
              onClick={openRecoverable}
              aria-label={tr("查看可清理条目")}
            >
              <strong>{bytes(totals.value.recoverable)}</strong>
              <ChevronRight size={16} aria-hidden />
            </button>
          ) : (
            <strong>
              {totals.value ? bytes(totals.value.recoverable) : "—"}
            </strong>
          )}
          <small>
            {totals.value
              ? tr("{0} 项可清理", count(totals.value.cleanable_entries))
              : totals.error || tr("正在计算…")}
          </small>
          {totals.error && (
            <button className="link" onClick={retryTotals}>
              {tr("重试")}
            </button>
          )}
        </div>
        <div>
          <span>{tr("最少磁盘剩余")}</span>
          <strong>{lowest ? bytes(lowest.disk!.available_bytes) : "—"}</strong>
          <small className={pressure ? "storage-caution" : undefined}>
            {!policy || !lowest
              ? tr("压力状态未知")
              : pressure
                ? tr("磁盘空间紧张")
                : tr("磁盘空间正常")}
          </small>
        </div>
      </div>
      <div className="storage-segments" aria-hidden="true">
        {categories.map((category) => (
          <span
            key={category}
            className={category}
            style={{ flexGrow: machine.categories[category].physical_bytes }}
          />
        ))}
      </div>
      <div className="storage-legend">
        {categories.map((category) => (
          <span key={category}>
            <i className={category} />
            {categoryLabel(category)}{" "}
            <b>{bytes(machine.categories[category].physical_bytes)}</b>
          </span>
        ))}
      </div>
    </section>
  );
}

async function rootGroups(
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

export function RootEntries({
  machine,
  root,
  socket,
  call,
  group,
  setGroup,
  prepare,
  busy,
  initialSort,
}: {
  machine: Machine;
  root: Root;
  socket?: string;
  call: StorageCall;
  group: string;
  setGroup: (group: string) => void;
  prepare: (
    entry: Entry,
    action: "clean" | "adopt" | "release" | "pin",
  ) => void;
  busy: boolean;
  initialSort: "physical" | "recoverable";
}) {
  const [result, setResult] = useState<Resource<Group[]>>({});
  const [query, search] = useState("");
  const [category, setCategory] = useState<Category | "all">("all");
  const [sort, setSort] = useState<"physical" | "recoverable">(initialSort);
  const [page, setPage] = useState(0);
  const [entryPath, setEntryPath] = useState<string>();
  useEffect(() => {
    setPage(0);
    setEntryPath(undefined);
  }, [group]);
  const [retry, setRetry] = useState(0);
  const deferred = useDeferredValue(query);
  useEffect(() => {
    let canceled = false;
    setResult({});
    rootGroups(call, socket, machine, root, () => canceled).then(
      (value) => {
        if (!canceled) setResult({ value });
      },
      (error) => {
        if (!canceled) setResult({ error: String(error) });
      },
    );
    return () => {
      canceled = true;
    };
  }, [
    call,
    socket,
    machine.client_id,
    machine.role,
    machine.index.indexed_at,
    root.path,
    root.entry_count,
    retry,
  ]);
  const groups = useMemo(
    () => sortGroups(result.value ?? [], category, deferred, sort),
    [result.value, category, deferred, sort],
  );
  const selectedExists = result.value?.some((item) => groupKey(item) === group);
  const visibleGroup = selectedExists === false ? "" : group;
  useEffect(() => {
    if (group && selectedExists === false) setGroup("");
  }, [group, selectedExists, setGroup]);
  const chosen = groups.find((item) => groupKey(item) === visibleGroup);
  const entries = useMemo(
    () =>
      [...(chosen?.entries ?? [])].sort((a, b) => {
        const size = b.physical_bytes - a.physical_bytes;
        if (sort === "physical") return size || a.path.localeCompare(b.path);
        const delta =
          (isRecoverable(b) ? b.physical_bytes : 0) -
          (isRecoverable(a) ? a.physical_bytes : 0);
        return delta || size || a.path.localeCompare(b.path);
      }),
    [chosen, sort],
  );
  const total = visibleGroup ? entries.length : groups.length;
  const current = Math.min(page, Math.max(0, Math.ceil(total / pageSize) - 1));
  const start = current * pageSize;
  const reset = () => {
    setPage(0);
    setEntryPath(undefined);
  };
  return (
    <>
      <div className="storage-controls storage-filters">
        <label className="storage-search">
          <Search size={15} aria-hidden />
          <input
            type="search"
            value={query}
            placeholder={tr("搜索项目或路径")}
            aria-label={tr("搜索项目或路径")}
            onChange={(event) => {
              search(event.target.value);
              reset();
            }}
          />
        </label>
        <span className="storage-select">
          <select
            aria-label={tr("分类")}
            value={category}
            onChange={(event) => {
              setCategory(event.target.value as typeof category);
              reset();
            }}
          >
            <option value="all">{tr("全部分类")}</option>
            {categories.map((key) => (
              <option key={key} value={key}>
                {categoryLabel(key)}
              </option>
            ))}
          </select>
          <ChevronDown size={13} aria-hidden />
        </span>
        <span className="storage-select">
          <select
            aria-label={tr("排序")}
            value={sort}
            onChange={(event) => {
              setSort(event.target.value as typeof sort);
              reset();
            }}
          >
            <option value="physical">{tr("按物理占用")}</option>
            <option value="recoverable">{tr("按可回收量")}</option>
          </select>
          <ChevronDown size={13} aria-hidden />
        </span>
      </div>
      {root.skipped_active > 0 && (
        <p className="storage-muted">
          {root.skipped_active === 1
            ? tr(
                "storage.single-directory::{0} 个使用中的目录未计入",
                count(root.skipped_active),
              )
            : tr("{0} 个使用中的目录未计入", count(root.skipped_active))}
        </p>
      )}
      {(root.errors > 0 ||
        root.omitted_entries > 0 ||
        root.skipped_mounts > 0 ||
        (!root.complete && !root.skipped_active)) && (
        <p className="storage-caution">
          {tr("此根目录的报告不完整，部分占用可能尚未计入。")}
        </p>
      )}
      {result.error ? (
        <Feedback error>
          {result.error}{" "}
          <button onClick={() => setRetry(retry + 1)}>{tr("重试")}</button>
        </Feedback>
      ) : !result.value ? (
        <Feedback>
          {tr("正在读取 {0} 个条目…", count(root.entry_count))}
        </Feedback>
      ) : !total ? (
        <Feedback>{tr("没有符合条件的条目")}</Feedback>
      ) : (
        <>
          <div className="storage-ledger">
            <div className="storage-ledger-head">
              <span>{visibleGroup ? tr("条目") : tr("项目或工作区")}</span>
              <span>{tr("大小")}</span>
            </div>
            {!visibleGroup
              ? groups.slice(start, start + pageSize).map((item) => (
                  <button
                    className="storage-row storage-jump"
                    key={groupKey(item)}
                    onClick={() => {
                      reset();
                      setGroup(groupKey(item));
                    }}
                  >
                    <span>
                      <b>{groupLabel(item)}</b>
                      <small>
                        {item.entries.length === 1
                          ? tr(
                              "storage.single-entry::{0} 个条目 · {1} 可回收",
                              count(item.entries.length),
                              bytes(item.recoverable),
                            )
                          : tr(
                              "{0} 个条目 · {1} 可回收",
                              count(item.entries.length),
                              bytes(item.recoverable),
                            )}
                      </small>
                    </span>
                    <strong>
                      {physicalUsage(item.physical, item.complete)}
                    </strong>
                    <ChevronRight size={15} aria-hidden />
                  </button>
                ))
              : entries.slice(start, start + pageSize).map((entry) => {
                  const open =
                    entryPath === entry.path ||
                    (entryPath === undefined && chosen?.entries.length === 1);
                  const badge = isRecoverable(entry)
                    ? "cleanable"
                    : entry.state;
                  const actions = entryActions(entry, root);
                  return (
                    <div className="storage-entry" key={entry.path}>
                      <button
                        className="storage-row storage-jump"
                        aria-expanded={open}
                        onClick={() => setEntryPath(open ? "" : entry.path)}
                      >
                        <span>
                          <b>{pathName(entry.path)}</b>
                          <small>
                            <span className={`storage-chip ${badge}`}>
                              {stateLabel(badge)}
                            </span>{" "}
                            {categoryLabel(entry.category)} ·{" "}
                            {reasonLabel(entry.reason)}
                          </small>
                        </span>
                        <UsageText usage={entry} complete={entry.complete} />
                        {open ? (
                          <ChevronDown size={15} aria-hidden />
                        ) : (
                          <ChevronRight size={15} aria-hidden />
                        )}
                      </button>
                      {open && (
                        <div className="storage-entry-details">
                          <code>{entry.path}</code>
                          <p>
                            <b>
                              {isRecoverable(entry)
                                ? tr("可清理")
                                : tr("按当前策略不可清理")}
                            </b>{" "}
                            · {reasonLabel(entry.reason)}
                          </p>
                          <p>{tr("最后修改 {0}", date(entry.newest_mtime))}</p>
                          {!socket && (
                            <div className="storage-actions">
                              {entry.category === "managed" && (
                                <button
                                  disabled={busy || !actions.canPreview}
                                  title={reasonLabel(entry.reason)}
                                  onClick={() => prepare(entry, "clean")}
                                >
                                  {tr("预览清理")}
                                </button>
                              )}
                              {actions.adopt && (
                                <button
                                  disabled={busy}
                                  onClick={() => prepare(entry, "adopt")}
                                >
                                  {tr("采纳目录")}
                                </button>
                              )}
                              {actions.release && (
                                <button
                                  disabled={busy}
                                  onClick={() => prepare(entry, "release")}
                                >
                                  {actions.scratch
                                    ? tr("释放保留")
                                    : tr("解除采纳")}
                                </button>
                              )}
                              {actions.pin && (
                                <button
                                  disabled={busy}
                                  onClick={() => prepare(entry, "pin")}
                                >
                                  {entry.pinned ? tr("取消固定") : tr("固定")}
                                </button>
                              )}
                            </div>
                          )}
                        </div>
                      )}
                    </div>
                  );
                })}
          </div>
          <Pager
            previous={current > 0 ? () => setPage(current - 1) : undefined}
            next={
              start + pageSize < total ? () => setPage(current + 1) : undefined
            }
          >
            {tr(
              "{0}–{1} / {2}",
              count(start + 1),
              count(Math.min(start + pageSize, total)),
              count(total),
            )}
          </Pager>
        </>
      )}
    </>
  );
}
