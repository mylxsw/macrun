import { useEffect, useRef, useState, type ReactNode } from "react";
import { tr, getLocale } from "./i18n.mjs";
import { bytes } from "./Performance";
import type { Usage } from "./storageModel";

export const pageSize = 40;
export const date = (time: number | null) =>
  time == null ? "—" : new Date(time).toLocaleString(getLocale());
export const count = (value: number) => value.toLocaleString(getLocale());
export function indexAge(time: number) {
  const minutes = Math.max(0, Math.floor((Date.now() - time) / 60_000));
  if (minutes === 0) return tr("刚刚更新");
  const relative = new Intl.RelativeTimeFormat(getLocale(), {
    numeric: "always",
  });
  const age =
    minutes < 60
      ? relative.format(-minutes, "minute")
      : minutes < 1440
        ? relative.format(-Math.floor(minutes / 60), "hour")
        : relative.format(-Math.floor(minutes / 1440), "day");
  return tr("{0}更新", age);
}

export type Resource<T> = { value?: T; error?: string };
export function useResource<T>(
  key: string | null,
  load: () => Promise<T>,
): Resource<T> {
  const [result, setResult] = useState<Resource<T> & { key: string }>({
    key: "",
  });
  const run = useRef(load);
  run.current = load;
  useEffect(() => {
    if (key === null) return;
    let canceled = false;
    run.current().then(
      (value) => {
        if (!canceled) setResult({ key, value });
      },
      (error) => {
        if (!canceled) setResult({ key, error: String(error) });
      },
    );
    return () => {
      canceled = true;
    };
  }, [key]);
  return result.key === key ? result : {};
}

export function Feedback({
  children,
  error = false,
}: {
  children: ReactNode;
  error?: boolean;
}) {
  return (
    <div
      className={error ? "storage-feedback error" : "storage-feedback"}
      role={error ? "alert" : "status"}
    >
      {children}
    </div>
  );
}

export function physicalUsage(bytesUsed: number, complete: boolean) {
  if (complete) return bytes(bytesUsed);
  return bytesUsed > 0 ? tr("至少 {0}", bytes(bytesUsed)) : tr("未统计");
}

export function UsageText({
  usage,
  complete = true,
}: {
  usage: Usage;
  complete?: boolean;
}) {
  const measured =
    usage.physical_bytes || usage.logical_bytes || usage.file_count;
  if (!complete && !measured)
    return <small className="storage-usage">{tr("未统计")}</small>;
  const files = count(usage.file_count);
  const logical = bytes(usage.logical_bytes);
  return (
    <span className="storage-usage">
      <strong>{physicalUsage(usage.physical_bytes, complete)}</strong>
      <small>
        {complete
          ? usage.file_count === 1
            ? tr("storage.single-file::{0} 逻辑 · {1} 个文件", logical, files)
            : tr("{0} 逻辑 · {1} 个文件", logical, files)
          : usage.file_count === 1
            ? tr(
                "storage.single-file::已统计 {0} 逻辑 · {1} 个文件",
                logical,
                files,
              )
            : tr("已统计 {0} 逻辑 · {1} 个文件", logical, files)}
      </small>
    </span>
  );
}

export function Pager({
  previous,
  next,
  children,
}: {
  previous?: () => void;
  next?: () => void;
  children?: ReactNode;
}) {
  return (
    <div className="storage-pager">
      <span>{children}</span>
      <button type="button" disabled={!previous} onClick={previous}>
        {tr("上一页")}
      </button>
      <button type="button" disabled={!next} onClick={next}>
        {tr("下一页")}
      </button>
    </div>
  );
}

export type Confirm = {
  title: string;
  verb: string;
  body: ReactNode;
  movedToTrash?: boolean;
  run?: () => Promise<unknown>;
  danger?: boolean;
};
export function ConfirmDialog({
  confirmation,
  close,
  success,
}: {
  confirmation: Confirm;
  close: () => void;
  success: () => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const lock = useRef(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    const dialog = ref.current;
    const origin = document.activeElement;
    dialog?.showModal();
    return () => {
      dialog?.close();
      if (origin instanceof HTMLElement && origin.isConnected) origin.focus();
    };
  }, []);
  return (
    <dialog
      ref={ref}
      className="dialog storage-dialog"
      aria-labelledby="storage-dialog-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!lock.current) close();
      }}
    >
      <h2 id="storage-dialog-title">{confirmation.title}</h2>
      {confirmation.body}
      {error && <Feedback error>{error}</Feedback>}
      <div className="actions">
        <button type="button" disabled={busy} onClick={close}>
          {confirmation.run ? tr("取消") : tr("关闭")}
        </button>
        {confirmation.run && (
          <button
            type="button"
            className={confirmation.danger ? "danger" : "primary"}
            disabled={busy || !!error}
            onClick={async () => {
              if (lock.current) return;
              lock.current = true;
              setBusy(true);
              try {
                await confirmation.run?.();
                success();
              } catch (failure) {
                setError(
                  tr("操作未确认完成，请刷新后核对状态。{0}", String(failure)),
                );
              } finally {
                lock.current = false;
                setBusy(false);
              }
            }}
          >
            {busy ? tr("正在处理…") : confirmation.verb}
          </button>
        )}
      </div>
    </dialog>
  );
}

export type Prepare = (prepare: () => Promise<Confirm>) => void;
