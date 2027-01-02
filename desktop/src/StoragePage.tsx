import { invoke } from "@tauri-apps/api/core";
import { ArrowLeft, ChevronRight, HardDrive, RefreshCw } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { tr } from "./i18n.mjs";
import { bytes } from "./Performance";
import { useLanguage } from "./useLanguage";
import { MachineSummary, RootEntries, Trend } from "./StorageInventory";
import { Audit, PolicySettings, Trash } from "./StorageMaintenance";
import {
  ConfirmDialog,
  count,
  date,
  indexAge,
  Feedback,
  UsageText,
  useResource,
  type Confirm,
  type Prepare,
  type Resource,
} from "./storageViews";
import {
  requestCleanupPreview,
  groupLabel,
  machineKey,
  machinePhysicalUsage,
  rootUsageComplete,
  reasonLabel,
  rootLabel,
  type Entry,
  type Machine,
  type PolicyReply,
  type Report,
  type StorageCall,
  type Totals,
} from "./storageModel";
import "./storage.css";
import { FleetList, useFleet } from "./storageFleet";
import type { ServerView } from "./format";

const request: StorageCall = (action, args = {}, serverSocket) =>
  invoke("storage_request", { action, args, serverSocket });
const measure = (serverSocket?: string, clientId?: string) =>
  invoke<Totals>("storage_totals", { serverSocket, clientId });

type Tab = "overview" | "trash" | "audit" | "policy";
const tabs = {
  overview: () => tr("占用总览"),
  trash: () => tr("回收站"),
  audit: () => tr("审计记录"),
  policy: () => tr("策略"),
};

type StoragePageProps = {
  servers?: ServerView[];
  onSettings: () => void;
  call?: StorageCall;
  summarize?: (socket?: string, clientId?: string) => Promise<Totals>;
};
export function StoragePage({
  servers = [],
  onSettings,
  call = request,
  summarize = measure,
}: StoragePageProps) {
  useLanguage();
  const [tab, setTab] = useState<Tab>("overview");
  const [serverSocket, setServerSocket] = useState("");
  const [socketInput, setSocketInput] = useState(
    () => localStorage.getItem("macrun.storage.serverSocket") ?? "",
  );
  const [remote, setRemote] = useState(false);
  const socket = remote ? serverSocket || "paired" : undefined;
  const [report, setReport] = useState<Resource<Report> & { source?: string }>(
    {},
  );
  const [scanBusy, setScanBusy] = useState(false);
  const [machineId, setMachineId] = useState("");
  const [rootPath, setRootPath] = useState("");
  const [rootSort, setRootSort] = useState<"physical" | "recoverable">(
    "physical",
  );
  const [group, setGroup] = useState("");
  const [revision, setRevision] = useState(0);
  const [reportRefresh, setReportRefresh] = useState(0);
  const scanAfterCleanup = useRef<
    { index: number; deadline: number } | undefined
  >(undefined);
  const [confirmation, setConfirmation] = useState<Confirm | null>(null);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState<{
    label: string;
    trash?: boolean;
  } | null>(null);
  const [preparing, setPreparing] = useState(false);
  const pending = useRef(false);
  const data = report.source === socket ? report.value : undefined;
  const fleet = useFleet(
    servers,
    tab === "overview" ? socket : undefined,
    call,
    revision,
  );
  const machines = remote ? fleet.machines : (data?.machines ?? []);
  const machine =
    machines.find(
      (candidate) => !candidate.stale && machineKey(candidate) === machineId,
    ) ?? (!socket ? machines[0] : undefined);
  const root = machine?.roots.find((candidate) => candidate.path === rootPath);
  const policy = useResource(
    tab === "policy" || tab === "trash" || (tab === "overview" && !socket)
      ? `policy:${revision}`
      : null,
    () => call<PolicyReply>("storage.policy"),
  );
  const busy = preparing || !!confirmation || scanBusy;

  useEffect(() => {
    if (tab !== "overview" || socket) return;
    let canceled = false;
    let timer: ReturnType<typeof setTimeout>;
    const update = async () => {
      let delay = 15_000;
      try {
        const value = await call<Report>(
          "storage.report",
          { limit: 0 },
          socket,
        );
        if (!Array.isArray(value.machines) || !Array.isArray(value.errors))
          throw Error(tr("存储报告不可用"));
        if (canceled) return;
        setReport({ source: socket, value });
        const pendingScan = scanAfterCleanup.current;
        if (
          pendingScan &&
          !socket &&
          (Date.now() > pendingScan.deadline ||
            value.machines[0]?.index.indexed_at !== pendingScan.index)
        ) {
          scanAfterCleanup.current = undefined;
        }
        if (
          (!socket && scanAfterCleanup.current) ||
          value.machines.some(
            (item) =>
              item.scan.running ||
              item.scan_requested ||
              item.index.indexed_at == null,
          )
        )
          delay = 1_500;
      } catch (failure) {
        if (canceled) return;
        setReport({ source: socket, error: String(failure) });
      }
      timer = setTimeout(update, delay);
    };
    void update();
    return () => {
      canceled = true;
      clearTimeout(timer);
    };
  }, [tab, socket, call, revision, reportRefresh]);

  const selections = JSON.stringify(
    machines.map((item) => [
      machineKey(item),
      item.client_id ?? null,
      item.index.indexed_at,
    ]),
  );
  const [summaries, setSummaries] = useState<Record<string, Resource<Totals>>>(
    {},
  );
  useEffect(() => {
    if (tab !== "overview" || socket) return;
    let canceled = false;
    const selected: [string, string | null, number | null][] =
      JSON.parse(selections);
    const retries = new Set<ReturnType<typeof setTimeout>>();
    const loadOne = async (
      key: string,
      client: string | null,
      indexedAt: number,
    ): Promise<void> => {
      if (canceled) return;
      const id = JSON.stringify([socket, key, indexedAt, revision]);
      const refreshGeneration = () => {
        setReportRefresh((value) => value + 1);
        const retry = setTimeout(() => {
          retries.delete(retry);
          void loadOne(key, client, indexedAt);
        }, 1_500);
        retries.add(retry);
      };
      try {
        const value = await summarize(socket, client ?? undefined);
        if (canceled) return;
        if (value.indexed_at !== indexedAt) refreshGeneration();
        else setSummaries((prior) => ({ ...prior, [id]: { value } }));
      } catch (failure) {
        if (canceled) return;
        const rejection = failure as { code?: string; message?: string } | null;
        if (rejection?.code === "index_changed") refreshGeneration();
        else
          setSummaries((prior) => ({
            ...prior,
            [id]: { error: rejection?.message || String(failure) },
          }));
      }
    };
    const load = async () => {
      for (const [key, client, indexedAt] of selected) {
        if (canceled) return;
        if (indexedAt !== null) await loadOne(key, client, indexedAt);
      }
    };
    setSummaries({});
    void load();
    return () => {
      canceled = true;
      retries.forEach(clearTimeout);
    };
  }, [selections, socket, tab, summarize, revision]);
  const totalsFor = (item: Machine): Resource<Totals> =>
    socket
      ? item.summary && item.index.indexed_at != null
        ? {
            value: {
              ...item.summary,
              indexed_at: item.index.indexed_at,
              roots: Object.fromEntries(
                item.roots
                  .filter((root) => root.recoverable)
                  .map((root) => [root.path, root.recoverable!]),
              ),
            },
          }
        : { error: tr("旧版不支持可回收量") }
      : (summaries[
          JSON.stringify([
            socket,
            machineKey(item),
            item.index.indexed_at,
            revision,
          ])
        ] ?? {});

  const retryTotals = () => setRevision((value) => value + 1);
  const selectRoot = (
    path: string,
    sort: "physical" | "recoverable" = "physical",
  ) => {
    setRootPath(path);
    setRootSort(sort);
    setGroup("");
  };
  const machineTotals = machine ? totalsFor(machine) : {};
  const recoverableRoot = Object.entries(machineTotals.value?.roots ?? {})
    .filter(([path]) => machine?.roots.some((item) => item.path === path))
    .reduce<[string, number] | undefined>(
      (largest, item) => (!largest || item[1] > largest[1] ? item : largest),
      undefined,
    );
  const prepare: Prepare = async (load) => {
    if (pending.current) return;
    pending.current = true;
    setError("");
    setNotice(null);
    setPreparing(true);
    try {
      setConfirmation(await load());
    } catch (failure) {
      setError(String(failure));
    } finally {
      pending.current = false;
      setPreparing(false);
    }
  };
  const entryAction = (
    entry: Entry,
    action: "clean" | "adopt" | "release" | "pin",
  ) =>
    prepare(async () => {
      if (action === "clean") {
        const { preview, args } = await requestCleanupPreview(call, entry);
        return {
          title: tr("清理预览"),
          verb: tr("确认移入回收站"),
          body: (
            <>
              <ul className="storage-preview-list">
                <li>
                  <code>{preview.path}</code>
                  <span>{bytes(preview.bytes)}</span>
                </li>
              </ul>
              <p>
                {tr("命中规则")} · {reasonLabel(preview.rule)}
              </p>
              <p>
                {args
                  ? tr("此操作会移入回收站，清空后才会释放空间。")
                  : tr("此条目受保护，无法清理。")}
              </p>
            </>
          ),
          movedToTrash: !!args,
          run: args ? () => call("storage.clean", args) : undefined,
        };
      }
      const title =
        action === "adopt"
          ? tr("采纳目录")
          : action === "release"
            ? entry.marker?.keep
              ? tr("释放保留")
              : tr("解除采纳")
            : entry.pinned
              ? tr("取消固定")
              : tr("固定");
      return {
        title,
        verb: title,
        body: (
          <>
            <p>
              <code>{entry.path}</code>
            </p>
            {action === "adopt" && (
              <p>{tr("采纳后，此目录将纳入自动清理策略。")}</p>
            )}
            {(action === "release" || (action === "pin" && entry.pinned)) && (
              <p>{tr("变更后，符合到期条件的条目可以被回收。")}</p>
            )}
          </>
        ),
        run: () =>
          call(`storage.${action}`, {
            path: entry.path,
            ...(action === "pin" ? { pinned: !entry.pinned } : {}),
          }),
      };
    });

  const changeSource = (nextRemote: boolean) => {
    setRemote(nextRemote);
    setMachineId("");
    setRootPath("");
    setGroup("");
    setError("");
    setNotice(null);
  };
  const changeTab = (next: Tab) => {
    setError("");
    setNotice(null);
    setTab(next);
  };
  return (
    <div className="storage-page">
      <header className="storage-heading">
        <div>
          <button
            className="storage-back link"
            onClick={onSettings}
            disabled={busy}
          >
            <ArrowLeft size={15} />
            {tr("设置")}
          </button>
          <h1>
            <HardDrive size={24} aria-hidden />
            {tr("存储")}
          </h1>
        </div>
        {tab === "overview" && (
          <button
            disabled={
              busy ||
              (remote && !machines.some((m) => !m.stale)) ||
              !!data?.machines.some(
                (item) => item.scan.running || item.scan_requested,
              )
            }
            onClick={async () => {
              setError("");
              setNotice(null);
              setScanBusy(true);
              try {
                if (remote) {
                  const sources = machine
                    ? [machine.source!]
                    : fleet.groups
                        .filter((g) => g.source.online && !g.group?.issue)
                        .map((g) => g.source.socket);
                  const results = await Promise.allSettled(
                    sources.map((source) =>
                      call<Report>(
                        "storage.scan",
                        {
                          limit: 0,
                          ...(machine?.client_id
                            ? { client_id: machine.client_id }
                            : {}),
                        },
                        source,
                      ),
                    ),
                  );
                  if (
                    !results.length ||
                    results.some(
                      (r) => r.status === "rejected" || r.value.errors.length,
                    )
                  )
                    throw tr("部分机器未能重新盘点");
                } else await call("storage.scan", { limit: 0 });
                setNotice({ label: tr("已请求重新扫描") });
                setRevision((value) => value + 1);
              } catch (failure) {
                setError(String(failure));
              } finally {
                setScanBusy(false);
              }
            }}
          >
            <RefreshCw size={15} />
            {tr("立即重新扫描")}
          </button>
        )}
      </header>
      <nav className="storage-tabs" aria-label={tr("存储分区")}>
        {(Object.keys(tabs) as Tab[]).map((key) => (
          <button
            key={key}
            aria-current={tab === key ? "page" : undefined}
            disabled={busy}
            onClick={() => changeTab(key)}
          >
            {tabs[key]()}
          </button>
        ))}
      </nav>

      {error && <Feedback error>{error}</Feedback>}
      {(notice || preparing) && (
        <Feedback>
          {preparing ? tr("正在准备操作…") : notice?.label}
          {notice?.trash && (
            <button className="link" onClick={() => changeTab("trash")}>
              {tr("查看回收站")}
            </button>
          )}
        </Feedback>
      )}
      {tab === "overview" && (
        <>
          <div className="storage-source">
            <div className="feature-seg" aria-label={tr("盘点来源")}>
              <button
                className={!remote ? "on" : ""}
                aria-pressed={!remote}
                disabled={busy}
                onClick={() => changeSource(false)}
              >
                {tr("本机")}
              </button>
              <button
                className={remote ? "on" : ""}
                aria-pressed={remote}
                disabled={busy}
                onClick={() => changeSource(true)}
              >
                {tr("多机汇总")}
              </button>
            </div>
            {machine?.index.indexed_at != null && (
              <small title={date(machine.index.indexed_at)}>
                {indexAge(machine.index.indexed_at)}
              </small>
            )}
          </div>
          {remote && (
            <>
              <p className="storage-muted">
                {tr("远程机器仅供查看，请在该机器上清理")}
              </p>
              <details className="storage-advanced">
                <summary>
                  {serverSocket ? tr("高级 · 正在使用控制套接字") : tr("高级")}
                </summary>
                <form
                  className="storage-socket"
                  onSubmit={(event) => {
                    event.preventDefault();
                    const path = socketInput.trim();
                    if (!path.startsWith("/")) {
                      setError(tr("请输入 server 控制套接字的绝对路径"));
                      return;
                    }
                    localStorage.setItem("macrun.storage.serverSocket", path);
                    setServerSocket(path);
                    changeSource(true);
                    setRevision((value) => value + 1);
                  }}
                >
                  <label>
                    {tr("Server 控制套接字")}{" "}
                    <input
                      value={socketInput}
                      placeholder="/path/to/server.sock"
                      onChange={(event) => setSocketInput(event.target.value)}
                      required
                    />
                  </label>
                  <button disabled={busy}>{tr("载入报告")}</button>
                  {serverSocket && (
                    <button
                      type="button"
                      onClick={() => {
                        setServerSocket("");
                        changeSource(true);
                      }}
                    >
                      {tr("使用已配对服务器")}
                    </button>
                  )}
                  <small>
                    {tr(
                      "从本机可访问的 server 控制套接字读取服务器和已连接执行器的报告。",
                    )}
                  </small>
                </form>
              </details>
            </>
          )}
          {!remote && report.source === socket && report.error ? (
            <Feedback error>
              {report.error}{" "}
              <button onClick={() => setRevision((value) => value + 1)}>
                {tr("重试")}
              </button>
            </Feedback>
          ) : (
            !remote && !data && <Feedback>{tr("正在读取存储报告…")}</Feedback>
          )}
          {data?.errors.map((item) => (
            <Feedback key={item.client_id} error>
              {item.client_id} · {item.code}
            </Feedback>
          ))}
          {!remote && data && !machine && (
            <Feedback>{tr("没有可用的机器报告")}</Feedback>
          )}
          {remote && !machine && (
            <FleetList
              fleet={fleet}
              select={(item) => {
                setMachineId(machineKey(item));
                setRootPath("");
                setGroup("");
              }}
            />
          )}
          {machine && (
            <>
              <nav className="storage-breadcrumb" aria-label={tr("存储层级")}>
                {remote && (
                  <>
                    <button
                      className="link"
                      disabled={busy}
                      onClick={() => {
                        setMachineId("");
                        setRootPath("");
                        setGroup("");
                      }}
                    >
                      {tr("所有机器")}
                    </button>
                    <ChevronRight size={14} aria-hidden />
                  </>
                )}
                <button
                  className="link"
                  disabled={busy || !root}
                  onClick={() => {
                    setRootPath("");
                    setGroup("");
                  }}
                >
                  {machine.name}
                </button>
                {root && (
                  <>
                    <ChevronRight size={14} aria-hidden />
                    <button
                      className="link"
                      disabled={busy || !group}
                      onClick={() => setGroup("")}
                    >
                      {rootLabel(root.role)}
                    </button>
                  </>
                )}
                {root && group && (
                  <>
                    <ChevronRight size={14} aria-hidden />
                    <span>
                      {groupLabel({
                        project: JSON.parse(group)[0],
                        workspace: JSON.parse(group)[1],
                        entries: [],
                      })}
                    </span>
                  </>
                )}
              </nav>
              {machine.scan.error && (
                <Feedback error>
                  {tr("扫描失败：{0}", machine.scan.error)}
                </Feedback>
              )}
              {(machine.scan.running || machine.scan_requested) && (
                <Feedback>
                  {tr(
                    "正在扫描，已检查 {0} 个条目",
                    count(machine.scan.visited),
                  )}
                </Feedback>
              )}
              {machine.index.indexed_at == null ? (
                <Feedback>{tr("等待首次索引完成")}</Feedback>
              ) : !root ? (
                <>
                  <MachineSummary
                    machine={machine}
                    totals={machineTotals}
                    openRecoverable={
                      !busy && recoverableRoot
                        ? () => selectRoot(recoverableRoot[0], "recoverable")
                        : undefined
                    }
                    retryTotals={retryTotals}
                    policy={socket ? undefined : policy.value?.policy}
                  />
                  {!machine.roots.length ? (
                    <Feedback>{tr("暂无根目录")}</Feedback>
                  ) : (
                    <div className="storage-ledger">
                      <div className="storage-ledger-head">
                        <span>{tr("根目录")}</span>
                        <span>{tr("大小")}</span>
                      </div>
                      {[...machine.roots]
                        .sort(
                          (a, b) =>
                            b.usage.physical_bytes - a.usage.physical_bytes,
                        )
                        .map((item) => (
                          <button
                            className="storage-row storage-jump"
                            key={item.path}
                            disabled={busy}
                            onClick={() => selectRoot(item.path)}
                          >
                            <span>
                              <b>{rootLabel(item.role)}</b>
                              <small>{item.path}</small>
                              {!!machineTotals.value?.roots[item.path] && (
                                <small className="storage-recoverable">
                                  {tr(
                                    "{0} 可回收",
                                    bytes(machineTotals.value.roots[item.path]),
                                  )}
                                </small>
                              )}
                              {item.disk && (
                                <small>
                                  {tr(
                                    "{0} 磁盘剩余",
                                    bytes(item.disk.available_bytes),
                                  )}
                                </small>
                              )}
                            </span>
                            <UsageText
                              usage={item.usage}
                              complete={rootUsageComplete(item)}
                            />
                            <ChevronRight size={15} aria-hidden />
                          </button>
                        ))}
                    </div>
                  )}
                  <Trend
                    key={JSON.stringify([socket, machineKey(machine)])}
                    id={JSON.stringify([socket, machineKey(machine)])}
                    totals={totalsFor(machine).value}
                    remote={remote}
                    incomplete={!machinePhysicalUsage(machine).complete}
                    points={machine.trend}
                    failed={machine.trend_error}
                  />
                </>
              ) : (
                <RootEntries
                  key={JSON.stringify([socket, machineKey(machine), root.path])}
                  machine={machine}
                  root={root}
                  socket={machine.source ?? socket}
                  call={call}
                  group={group}
                  setGroup={setGroup}
                  prepare={entryAction}
                  initialSort={rootSort}
                  busy={busy}
                />
              )}
            </>
          )}
        </>
      )}
      {tab === "trash" && (
        <>
          <p className="storage-muted">{tr("此页显示并操作本机的回收站。")}</p>
          <Trash
            key={revision}
            call={call}
            revision={revision}
            prepare={prepare}
            busy={busy}
            policy={policy.value?.policy}
          />
        </>
      )}
      {tab === "audit" && (
        <>
          <p className="storage-muted">{tr("此页显示本机的审计记录。")}</p>
          <Audit call={call} revision={revision} />
        </>
      )}
      {tab === "policy" && (
        <>
          <p className="storage-muted">{tr("此页的存储策略仅应用于本机。")}</p>
          <PolicySettings
            current={policy}
            call={call}
            prepare={prepare}
            busy={busy}
          />
        </>
      )}
      {confirmation && (
        <ConfirmDialog
          confirmation={confirmation}
          close={() => setConfirmation(null)}
          success={() => {
            setConfirmation(null);
            if (
              confirmation.movedToTrash &&
              machine?.index.indexed_at != null
            ) {
              scanAfterCleanup.current = {
                index: machine.index.indexed_at,
                deadline: Date.now() + 30_000,
              };
            }
            setNotice(
              confirmation.movedToTrash
                ? { label: tr("已移入回收站"), trash: true }
                : { label: tr("操作已完成") },
            );
            setRevision((value) => value + 1);
          }}
        />
      )}
    </div>
  );
}
