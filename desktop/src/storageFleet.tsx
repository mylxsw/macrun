import { useEffect, useRef, useState } from "react";
import { ChevronRight } from "lucide-react";
import { tr } from "./i18n.mjs";
import type { ServerView } from "./format";
import { date, Feedback, physicalUsage } from "./storageViews";
import {
  machineKey,
  machinePhysicalUsage,
  categories,
  type Machine,
  type Report,
  type StorageCall,
} from "./storageModel";

type Source = {
  socket: string;
  label: string;
  online: boolean;
  identity: string;
};
type Group = { rows: Machine[]; issue?: string; missing: Map<string, string> };
const failure = (code: string) => {
  if (code === "server_offline") return tr("未连接");
  if (code === "offline") return tr("离线");
  if (
    code === "fleet_unsupported" ||
    code === "inventory_unsupported" ||
    code === "unsupported local action"
  )
    return tr("旧版不支持存储报告");
  return tr("读取失败");
};

// Keep failures local to a single server or worker. The last reading is for
// display only and must never be used to open a new page or trigger a scan.
function merge(
  group: Group | undefined,
  source: Source,
  report?: Report,
  issue?: string,
): Group {
  const rows: Machine[] = (report?.machines ?? []).map((m) => ({
    ...m,
    stale: undefined,
    source: source.socket,
  }));
  const missing = new Map(report?.errors.map((e) => [e.client_id, e.code]));
  for (const old of group?.rows ?? []) {
    if (rows.some((m) => m.client_id === old.client_id)) continue;
    const reason = issue || missing.get(old.client_id ?? "") || "offline";
    rows.push({ ...old, stale: reason });
    missing.delete(old.client_id ?? "");
  }
  return { rows, issue, missing };
}

export function useFleet(
  servers: ServerView[],
  socket: string | undefined,
  call: StorageCall,
  revision: number,
) {
  const sources: Source[] = !socket
    ? []
    : socket === "paired"
      ? servers.map((s) => ({
          socket: "paired:" + s.id,
          label: s.label,
          online: s.connection?.state === "connected",
          identity: JSON.stringify([s.id, s.address]),
        }))
      : [
          {
            socket,
            label: tr("Server 控制套接字"),
            online: true,
            identity: socket,
          },
        ];
  const key = JSON.stringify(sources);
  const [records, setRecords] = useState<Record<string, Group>>({});
  const retry = useRef<(source: Source) => void>(() => {});
  useEffect(() => {
    let cancelled = false;
    const timers = new Map<string, ReturnType<typeof setTimeout>>();
    const loading = new Set<string>();
    async function load(source: Source, manual = false) {
      if (loading.has(source.identity)) return;
      loading.add(source.identity);
      clearTimeout(timers.get(source.identity));
      let report: Report | undefined, issue: string | undefined;
      if (!source.online && !manual) issue = "server_offline";
      else
        try {
          const result = await call<Report>(
            "storage.report",
            { limit: 0 },
            source.socket,
          );
          if (!Array.isArray(result.machines) || !Array.isArray(result.errors))
            throw Error();
          const errors = [...result.errors];
          const machines = result.machines.filter((m) => {
            if (
              m?.index &&
              m.scan &&
              Array.isArray(m.roots) &&
              categories.every((key) =>
                Number.isFinite(m.categories?.[key]?.physical_bytes),
              )
            )
              return true;
            errors.push({
              client_id: m?.client_id ?? "",
              code: "invalid_worker_report",
            });
            return false;
          });
          report = { machines, errors };
        } catch (error) {
          issue = String(error);
          report = undefined;
        }
      loading.delete(source.identity);
      if (cancelled) return;
      setRecords((prev) => ({
        ...prev,
        [source.identity]: merge(prev[source.identity], source, report, issue),
      }));
      if (source.online) {
        const waiting = report?.machines.some(
          (m) =>
            m.scan.running || m.scan_requested || m.index.indexed_at == null,
        );
        const timer = setTimeout(
          () => {
            timers.delete(source.identity);
            void load(source);
          },
          waiting ? 1500 : 15000,
        );
        timers.set(source.identity, timer);
      }
    }
    retry.current = (source) => void load(source, true);
    for (const source of JSON.parse(key) as Source[]) void load(source);
    return () => {
      cancelled = true;
      timers.forEach((timer) => clearTimeout(timer));
    };
  }, [key, call, revision]);
  const groups = sources.map((source) => ({
    source,
    group: records[source.identity],
  }));
  const machines = groups.flatMap(({ group }) => group?.rows ?? []);
  return { groups, machines, retry: (source: Source) => retry.current(source) };
}

export function FleetList({
  fleet,
  select,
}: {
  fleet: ReturnType<typeof useFleet>;
  select: (m: Machine) => void;
}) {
  if (!fleet.groups.length) return <Feedback>{tr("未连接")}</Feedback>;
  return (
    <>
      {fleet.groups.map(({ source, group }) => (
        <section key={source.socket} className="storage-ledger">
          <div className="storage-ledger-head">
            <span>
              {fleet.groups.length > 1
                ? source.label
                : source.label + " · " + tr("机器")}
            </span>
            <span>{tr("物理占用")}</span>
          </div>
          {!group ? (
            <Feedback>{tr("正在读取存储报告…")}</Feedback>
          ) : (
            <>
              {group.issue && (
                <Feedback>
                  {failure(group.issue)}{" "}
                  <button onClick={() => fleet.retry(source)}>
                    {tr("重试")}
                  </button>
                </Feedback>
              )}
              {!group.issue && !group.rows.length && !group.missing.size && (
                <Feedback>{tr("没有可用的机器报告")}</Feedback>
              )}
              {Array.from(group.missing, ([id, code]) => (
                <Feedback key={id}>
                  {tr("执行器")}
                  {group.missing.size > 1 ? " · " + id.slice(0, 8) : ""} ·{" "}
                  {failure(code)}{" "}
                  <button onClick={() => fleet.retry(source)}>
                    {tr("重试")}
                  </button>
                </Feedback>
              ))}
              {group.rows.map((m) => {
                const duplicate = group.rows.some(
                  (other) => other !== m && other.name === m.name,
                );
                const at = m.index.indexed_at;
                const usage = machinePhysicalUsage(m);
                const complete = usage.complete;
                const used = at == null ? undefined : usage.bytes;
                const details = (
                  <>
                    <span>
                      <b>
                        {m.name}
                        {duplicate && m.client_id
                          ? " · " + m.client_id.slice(0, 8)
                          : ""}
                      </b>
                      <small>
                        {m.role === "server" ? tr("服务器") : tr("执行器")}
                        {at != null && " · " + date(at)}
                      </small>
                      <small>
                        {m.stale
                          ? m.stale === "server_offline"
                            ? tr("离线")
                            : failure(m.stale)
                          : at == null
                            ? tr("等待首次索引完成")
                            : !m.summary
                              ? tr("旧版不支持可回收量")
                              : tr(
                                  "{0} 可回收",
                                  physicalUsage(
                                    m.summary.recoverable,
                                    complete,
                                  ),
                                )}
                      </small>
                      {m.stale && m.summary && (
                        <small>
                          {tr(
                            "{0} 可回收",
                            physicalUsage(m.summary.recoverable, complete),
                          )}
                        </small>
                      )}
                      {at != null && !complete && (
                        <small>{tr("部分目录或条目未计入统计。")}</small>
                      )}
                    </span>
                    <strong>
                      {used == null
                        ? tr("未统计")
                        : physicalUsage(used, complete)}
                    </strong>
                  </>
                );
                return m.stale ? (
                  <div
                    key={machineKey(m)}
                    className="storage-row storage-stale"
                  >
                    {details}
                    <button
                      className="link"
                      onClick={() => fleet.retry(source)}
                    >
                      {tr("重试")}
                    </button>
                  </div>
                ) : (
                  <button
                    key={machineKey(m)}
                    className="storage-row storage-jump"
                    onClick={() => select(m)}
                  >
                    {details}
                    <ChevronRight size={15} aria-hidden />
                  </button>
                );
              })}
            </>
          )}
        </section>
      ))}
    </>
  );
}
