import { invoke } from "@tauri-apps/api/core";
import { ChevronDown } from "lucide-react";
import { useState } from "react";
import { tr } from "./i18n.mjs";
import { bytes } from "./Performance";
import {
  automaticTrashDays,
  pathName,
  reasonLabel,
  type AuditPage,
  type Policy,
  type PolicyNumber,
  type PolicyReply,
  type StorageCall,
  type TrashItem,
  type TrashPage,
} from "./storageModel";
import {
  count,
  date,
  Feedback,
  Pager,
  pageSize,
  useResource,
  type Prepare,
  type Resource,
} from "./storageViews";

const actionLabels: Record<string, () => string> = {
  trash: () => tr("移入回收站"),
  purge: () => tr("永久清空"),
  restore: () => tr("storage.restore::恢复"),
  policy: () => tr("策略"),
  "storage.adopt": () => tr("采纳目录"),
  "storage.pin": () => tr("固定状态"),
  "storage.release": () => tr("解除保留或采纳"),
};

function TrashPreview({ items }: { items: TrashItem[] }) {
  const [offset, setOffset] = useState(0);
  return (
    <>
      <ul className="storage-preview-list">
        {items.slice(offset, offset + pageSize).map((item) => (
          <li key={item.id}>
            <code>{item.path}</code>
            <span>{bytes(item.bytes)}</span>
          </li>
        ))}
      </ul>
      {items.length > pageSize && (
        <Pager
          previous={offset ? () => setOffset(offset - pageSize) : undefined}
          next={
            offset + pageSize < items.length
              ? () => setOffset(offset + pageSize)
              : undefined
          }
        >
          {tr(
            "{0}–{1} / {2}",
            count(offset + 1),
            count(Math.min(offset + pageSize, items.length)),
            count(items.length),
          )}
        </Pager>
      )}
    </>
  );
}
function TrashRetentionNotice({
  policy,
}: {
  policy?: Pick<Policy, "automatic" | "trash_days">;
}) {
  const days = automaticTrashDays(policy);
  return days == null ? null : (
    <p>
      {days === 1
        ? tr(
            "storage.single-day::移入回收站的条目将在 {0} 天后自动永久删除。",
            count(days),
          )
        : tr("移入回收站的条目将在 {0} 天后自动永久删除。", count(days))}
    </p>
  );
}

export function Trash({
  call,
  revision,
  prepare,
  busy,
  policy,
}: {
  call: StorageCall;
  revision: number;
  prepare: Prepare;
  busy: boolean;
  policy?: Policy;
}) {
  const [offsets, setOffsets] = useState([0]);
  const offset = offsets[offsets.length - 1];
  const resource = useResource(`trash:${revision}:${offset}`, () =>
    call<TrashPage>("storage.trash.list", { offset, limit: pageSize }),
  );
  const page = resource.value;
  const previewPurge = () =>
    prepare(async () => {
      const items = new Map<string, TrashItem>();
      // Read all preview pages before showing the immutable ID set to confirm.
      for (let offset = 0; ; offset += 100) {
        const preview = await call<{ dry_run: boolean; items: TrashItem[] }>(
          "storage.trash.purge",
          { offset, limit: 100 },
        );
        if (!preview.dry_run) throw Error(tr("未收到有效的清理预览"));
        for (const item of preview.items) {
          if (items.has(item.id))
            throw Error(tr("回收站内容已变化，请重新预览"));
          items.set(item.id, item);
        }
        if (preview.items.length < 100) break;
      }
      const reviewed = [...items.values()];
      const physical = reviewed.reduce((sum, item) => sum + item.bytes, 0);
      return {
        title: tr("永久清空本机回收站"),
        verb: tr("确认永久清空"),
        danger: true,
        body: (
          <>
            <p>
              {reviewed.length === 1
                ? tr(
                    "storage.single-purge::将永久清空预览中的 {0} 项，预计释放 {1}。清空后无法恢复。",
                    count(reviewed.length),
                    bytes(physical),
                  )
                : tr(
                    "将永久清空预览中的 {0} 项，预计释放 {1}。清空后无法恢复。",
                    count(reviewed.length),
                    bytes(physical),
                  )}
            </p>
            <p>{tr("此操作只清空本机回收站中的预览条目。")}</p>
            <TrashPreview items={reviewed} />
          </>
        ),
        run: reviewed.length
          ? async () => {
              let removed = 0;
              for (const item of reviewed) {
                try {
                  await call("storage.trash.purge", {
                    id: item.id,
                    confirm: item.id,
                  });
                  removed += 1;
                } catch (error) {
                  throw Error(
                    tr("已确认清空 {0} 项。{1}", count(removed), String(error)),
                  );
                }
              }
            }
          : undefined,
      };
    });
  if (resource.error) return <Feedback error>{resource.error}</Feedback>;
  if (!page) return <Feedback>{tr("正在读取回收站…")}</Feedback>;
  return (
    <>
      <div className="storage-section-head">
        <p>{tr("移入回收站后可以恢复。只有清空回收站才会释放磁盘空间。")}</p>
        <button
          disabled={busy || !page.items.length || !!page.errors.length}
          onClick={previewPurge}
        >
          {tr("立即清空…")}
        </button>
      </div>
      <TrashRetentionNotice policy={policy} />
      {page.errors.map((failure) => (
        <Feedback error key={failure.root}>
          {failure.root} · {failure.error}
        </Feedback>
      ))}
      {!page.items.length ? (
        <Feedback>{tr("回收站为空")}</Feedback>
      ) : (
        <div className="storage-ledger storage-trash-ledger">
          <div className="storage-ledger-head">
            <span>{tr("原位置")}</span>
            <span>{tr("预计释放空间")}</span>
            <span className="storage-trash-action-spacer" aria-hidden>
              {tr("storage.restore::恢复")}
            </span>
          </div>
          {page.items.map((item) => (
            <div className="storage-row" key={item.id}>
              <span>
                <b>{pathName(item.path)}</b>
                <small>{item.path}</small>
                <small>
                  {date(item.moved_at)} · {reasonLabel(item.rule)}
                </small>
              </span>
              <strong>{bytes(item.bytes)}</strong>
              <button
                disabled={busy}
                onClick={() =>
                  prepare(async () => ({
                    title: tr("恢复条目"),
                    verb: tr("storage.restore::恢复"),
                    body: <p>{tr("恢复至原位置 {0}", item.path)}</p>,
                    run: () => call("storage.trash.restore", { id: item.id }),
                  }))
                }
              >
                {tr("storage.restore::恢复")}
              </button>
            </div>
          ))}
        </div>
      )}
      {(offset > 0 || page.next_offset != null) && (
        <Pager
          previous={
            offset > 0 ? () => setOffsets(offsets.slice(0, -1)) : undefined
          }
          next={
            page.next_offset == null
              ? undefined
              : () => setOffsets([...offsets, page.next_offset!])
          }
        />
      )}
    </>
  );
}

export function Audit({
  call,
  revision,
}: {
  call: StorageCall;
  revision: number;
}) {
  const [root, setRoot] = useState("");
  const [cursors, setCursors] = useState<(number | null)[]>([null]);
  const before = cursors[cursors.length - 1];
  const resource = useResource(`audit:${root}:${revision}:${before}`, () =>
    call<AuditPage>("storage.audit", {
      limit: pageSize,
      ...(before != null ? { before } : {}),
      ...(root ? { path: root } : {}),
    }),
  );
  const page = resource.value;
  return (
    <>
      <label className="storage-controls">
        {tr("审计目录")}{" "}
        <span className="storage-select">
          <select
            value={root}
            onChange={(event) => {
              setRoot(event.target.value);
              setCursors([null]);
            }}
          >
            <option value="">{tr("主审计记录")}</option>
            {Array.from(
              new Set([...(page?.roots ?? []), ...(root ? [root] : [])]),
            ).map((path) => (
              <option key={path} value={path}>
                {path}
              </option>
            ))}
          </select>
          <ChevronDown size={13} aria-hidden />
        </span>
      </label>
      {resource.error ? (
        <Feedback error>{resource.error}</Feedback>
      ) : !page ? (
        <Feedback>{tr("正在读取审计记录…")}</Feedback>
      ) : !page.entries.length ? (
        <Feedback>{tr("暂无审计记录")}</Feedback>
      ) : (
        <div className="storage-ledger">
          <div className="storage-ledger-head">
            <span>{tr("操作与规则")}</span>
            <span>{tr("已释放空间")}</span>
          </div>
          {page.entries.map((entry) => (
            <div className="storage-row" key={entry.id}>
              <span>
                <b>
                  {actionLabels[entry.action]?.() ?? entry.action} ·{" "}
                  {reasonLabel(entry.rule)}
                </b>
                <small>
                  {date(entry.at)} ·{" "}
                  {entry.actor === "worker_control"
                    ? tr("本机执行器")
                    : entry.actor}{" "}
                  ·{" "}
                  {{
                    succeeded: tr("成功"),
                    failed: tr("失败"),
                    pending: tr("待确认"),
                  }[entry.result] ?? entry.result}
                </small>
                {entry.path && <small>{entry.path}</small>}
                {entry.detail && <small>{entry.detail}</small>}
              </span>
              <span className="storage-usage">
                {entry.reclaimed_bytes > 0 ? (
                  <strong>{bytes(entry.reclaimed_bytes)}</strong>
                ) : (
                  <small>—</small>
                )}
                {entry.bytes > 0 && (
                  <small>{tr("{0} 涉及", bytes(entry.bytes))}</small>
                )}
              </span>
            </div>
          ))}
        </div>
      )}
      {page && (before != null || page.next_before != null) && (
        <Pager
          previous={
            before != null ? () => setCursors(cursors.slice(0, -1)) : undefined
          }
          next={
            page.next_before == null
              ? undefined
              : () => setCursors([...cursors, page.next_before])
          }
        />
      )}
    </>
  );
}

const policyFields: [PolicyNumber, () => string, number][] = [
  ["keep_notice_days", () => tr("保留提醒（天）"), 36500],
  ["keep_expiry_days", () => tr("保留到期（天）"), 36500],
  ["archive_days", () => tr("归档保留（天）"), 36500],
  ["adopted_days", () => tr("采纳目录保留（天）"), 36500],
  ["trash_days", () => tr("回收站保留（天）"), 36500],
  ["tombstone_days", () => tr("去重记录保留（天）"), 36500],
  ["mirror_days", () => tr("未引用镜像保留（天）"), 36500],
  ["log_max_mib", () => tr("日志单文件上限（MiB）"), 4096],
  ["log_copies", () => tr("日志保留副本"), 100],
  ["pressure_percent", () => tr("最少剩余比例（%）"), 100],
  ["pressure_gib", () => tr("最少剩余空间（GiB）"), 1000000],
];

export function PolicySettings({
  current,
  call,
  prepare,
  busy,
}: {
  current: Resource<PolicyReply>;
  call: StorageCall;
  prepare: Prepare;
  busy: boolean;
}) {
  const [numbers, setNumbers] = useState<Partial<Record<PolicyNumber, string>>>(
    {},
  );
  const [flags, setFlags] = useState<
    Partial<Pick<Policy, "automatic" | "allow_request_replay">>
  >({});
  const policy = current.value?.policy;
  return (
    <>
      {current.error ? (
        <Feedback error>{current.error}</Feedback>
      ) : !policy ? (
        <Feedback>{tr("正在读取策略…")}</Feedback>
      ) : (
        <form
          className="storage-policy"
          onSubmit={(event) => {
            event.preventDefault();
            const update = {
              ...flags,
              ...Object.fromEntries(
                Object.entries(numbers).map(([key, value]) => [
                  key,
                  Number(value),
                ]),
              ),
            };
            const effective = { ...policy, ...update };
            prepare(async () => ({
              title: tr("保存存储策略"),
              verb: tr("保存"),
              body: (
                <>
                  <p>
                    {effective.automatic
                      ? tr(
                          "开启后，到期条目会自动移入回收站。磁盘空间不足时，闲置超过 1 小时的临时工作区、已采纳的归档和目录即使未到期，也可能被移入回收站。已固定和设为保留的条目不会因磁盘空间不足被提前回收。",
                        )
                      : tr(
                          "关闭后，此策略将停止自动回收到期条目和响应低磁盘压力。仍可手动清理。",
                        )}
                  </p>
                  <TrashRetentionNotice policy={effective} />
                  {update.allow_request_replay === true && (
                    <p>{tr("去重记录到期后，同一请求可能再次执行。")}</p>
                  )}
                </>
              ),
              run: async () => {
                await call("storage.policy", { policy: update });
                setNumbers({});
                setFlags({});
              },
            }));
          }}
        >
          <label className="storage-switch">
            <input
              type="checkbox"
              checked={flags.automatic ?? policy.automatic}
              onChange={(event) =>
                setFlags({ ...flags, automatic: event.target.checked })
              }
            />{" "}
            {tr("自动维护与磁盘压力守卫")}
          </label>
          <label className="storage-switch">
            <input
              type="checkbox"
              checked={
                flags.allow_request_replay ?? policy.allow_request_replay
              }
              onChange={(event) =>
                setFlags({
                  ...flags,
                  allow_request_replay: event.target.checked,
                })
              }
            />{" "}
            {tr("允许过期请求重放")}
          </label>
          <p>{tr("去重记录到期后，同一请求可能再次执行。")}</p>
          <p>
            {tr(
              "到期天数设为 0 时关闭对应的到期规则。两个磁盘警戒阈值设为 0 时关闭压力触发。",
            )}
          </p>
          <div className="storage-policy-fields">
            {policyFields.map(([key, label, max]) => (
              <label key={key}>
                <span>{label()}</span>
                <input
                  type="number"
                  min={0}
                  max={max}
                  step={1}
                  required
                  value={numbers[key] ?? policy[key]}
                  onChange={(event) =>
                    setNumbers({ ...numbers, [key]: event.target.value })
                  }
                />
              </label>
            ))}
          </div>
          <button
            className="primary"
            disabled={
              busy || ![...Object.keys(numbers), ...Object.keys(flags)].length
            }
          >
            {tr("保存存储策略")}
          </button>
        </form>
      )}
      <WatchRoots
        active={current.value?.watch_roots}
        busy={busy}
        prepare={prepare}
      />
    </>
  );
}

function WatchRoots({
  active,
  busy,
  prepare,
}: {
  active?: string[];
  busy: boolean;
  prepare: Prepare;
}) {
  const saved = useResource("watch-roots", () =>
    invoke<string[]>("storage_watch_roots"),
  );
  const [draft, setDraft] = useState<string>();
  const text = draft ?? (saved.value ?? active ?? []).join("\n");
  return (
    <form
      className="storage-policy"
      onSubmit={(event) => {
        event.preventDefault();
        const roots = Array.from(
          new Set(
            text
              .split("\n")
              .map((path) => path.trim())
              .filter(Boolean),
          ),
        );
        prepare(async () => ({
          title: tr("保存额外只读根"),
          verb: tr("保存"),
          body: (
            <p>
              {tr("这些根目录将在下次启动执行器时开始盘点，每行一个绝对路径。")}
            </p>
          ),
          run: async () => {
            await invoke("storage_watch_roots", { roots });
            setDraft(roots.join("\n"));
          },
        }));
      }}
    >
      <label className="storage-watch">
        <b>{tr("额外只读根")}</b>
        <span>{tr("每行一个绝对路径。重连执行器后应用。")}</span>
        <textarea
          rows={4}
          value={text}
          disabled={!!saved.error || (!saved.value && !active)}
          onChange={(event) => setDraft(event.target.value)}
        />
      </label>
      {saved.error && <Feedback error>{saved.error}</Feedback>}
      <button disabled={busy || draft === undefined || !!saved.error}>
        {tr("保存额外只读根")}
      </button>
    </form>
  );
}
