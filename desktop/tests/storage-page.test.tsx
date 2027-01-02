// @vitest-environment jsdom
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  within,
  waitFor,
} from "@testing-library/react";
import { setLanguage } from "../src/i18n.mjs";
import { StoragePage } from "../src/StoragePage";
import type {
  Entry,
  Machine,
  Root,
  StorageCall,
  TrashItem,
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
  entry_count: 2,
  groups: [],
  next_offset: null,
};
const machine: Machine = {
  name: "Fixture Mac",
  role: "worker",
  categories,
  roots: [root],
  index: { indexed_at: Date.now() },
  scan: { running: false, visited: 2 },
  scan_requested: false,
};
const entry: Entry = {
  ...usage,
  category: "managed",
  path: "/fixture/expired",
  kind: "managed_workspace",
  state: "idle",
  cleanable: true,
  reason: "keep_expired",
  newest_mtime: Date.now(),
  complete: true,
  marker: { keep: true },
};
const locked: Entry = {
  ...entry,
  path: "/fixture/locked",
  state: "active",
  reason: "in_use",
  cleanable: false,
};
const summarize = async () => ({
  used: 4096,
  recoverable: 4096,
  indexed_at: machine.index.indexed_at!,
  cleanable_entries: 1,
  roots: { [root.path]: 4096 },
});

function start(call: ReturnType<typeof vi.fn>, measure = summarize) {
  render(
    <StoragePage
      onSettings={vi.fn()}
      call={call as StorageCall}
      summarize={measure}
    />,
  );
}
function report(entries = [entry, locked]) {
  const fixture = { ...root, entry_count: entries.length };
  return {
    overview: { machines: [{ ...machine, roots: [fixture] }], errors: [] },
    page: (offset: number) => ({
      groups: [
        {
          project: "Fixture project",
          workspace: null,
          entries: entries.slice(offset, offset + 1200),
        },
      ],
      next_offset: offset + 1200 < entries.length ? offset + 1200 : null,
    }),
  };
}
async function openProject() {
  fireEvent.click(
    await screen.findByRole("button", { name: /Worker workspace/ }),
  );
  fireEvent.click(
    await screen.findByRole("button", { name: /Fixture project/ }),
  );
}
beforeEach(() => {
  localStorage.clear();
  setLanguage("en");
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true;
  };
  HTMLDialogElement.prototype.close = function () {
    this.open = false;
  };
});
afterEach(cleanup);

test("reports loading, empty and backend failure states", async () => {
  const call = vi.fn(async (action: string) => {
    if (action === "storage.policy") return { policy: {} };
    return { machines: [], errors: [] };
  });
  start(call);
  expect(screen.getByText("Loading storage report…")).toBeTruthy();
  expect(await screen.findByText("No machine reports available")).toBeTruthy();
  cleanup();
  start(
    vi.fn(async () => {
      throw Error("worker disconnected");
    }),
  );
  expect((await screen.findByRole("alert")).textContent).toContain(
    "worker disconnected",
  );
});

test("keeps a protected entry disabled and only sends a preview token after confirmation", async () => {
  const data = report();
  const actions = vi.fn(
    async (action: string, args?: { root?: string; confirm?: string }) => {
      if (action === "storage.report") return data.overview;
      if (action === "storage.root_page") return data.page(0);
      if (action === "storage.clean" && !args?.confirm) {
        return {
          dry_run: true,
          items: [
            {
              path: entry.path,
              bytes: 4096,
              rule: "keep_expired",
              protected: false,
              confirm: "reviewed-token",
            },
          ],
        };
      }
      return {};
    },
  );
  start(actions);
  await openProject();
  fireEvent.click(
    screen.getByRole("button", { name: /locked.*Directory in use or locked/ }),
  );
  expect(
    (
      screen.getByRole("button", {
        name: "Preview cleanup",
      }) as HTMLButtonElement
    ).disabled,
  ).toBe(true);
  expect(screen.getByText("Protected under current policy")).toBeTruthy();
  fireEvent.click(
    screen.getByRole("button", {
      name: /expired.*Workspace retention expired/,
    }),
  );
  fireEvent.click(screen.getByRole("button", { name: "Preview cleanup" }));
  let modal = await screen.findByRole("dialog", { name: "Cleanup preview" });
  expect(modal.textContent).toContain(entry.path);
  expect(actions).toHaveBeenCalledWith("storage.clean", { path: entry.path });
  expect(actions).not.toHaveBeenCalledWith(
    "storage.clean",
    expect.objectContaining({ confirm: expect.anything() }),
  );
  fireEvent.click(within(modal).getByRole("button", { name: "Cancel" }));
  fireEvent.click(screen.getByRole("button", { name: "Preview cleanup" }));
  modal = await screen.findByRole("dialog", { name: "Cleanup preview" });
  fireEvent.click(within(modal).getByRole("button", { name: "Move to Trash" }));
  expect(await screen.findByText("Moved to Trash")).toBeTruthy();
  expect(actions).toHaveBeenCalledWith("storage.clean", {
    path: entry.path,
    confirm: "reviewed-token",
  });
});

test("filters outside the current page of a 22,048-entry root", async () => {
  const data = report(
    Array.from({ length: 22048 }, (_, n) => ({
      ...locked,
      path: "/fixture/sample-" + String(n).padStart(5, "0"),
    })),
  );
  const call = vi.fn(
    async (action: string, args?: { root?: string; offset?: number }) =>
      action === "storage.report"
        ? data.overview
        : action === "storage.root_page"
          ? data.page(args?.offset ?? 0)
          : {},
  );
  start(call);
  await openProject();
  expect(screen.getAllByRole("button", { name: /sample-/ })).toHaveLength(40);
  fireEvent.click(screen.getByRole("button", { name: "Next page" }));
  expect(screen.getByRole("button", { name: /sample-00040/ })).toBeTruthy();
  fireEvent.change(screen.getByRole("searchbox"), {
    target: { value: "sample-22047" },
  });
  expect(
    await screen.findByRole("button", { name: /sample-22047/ }),
  ).toBeTruthy();
  expect(screen.getAllByRole("button", { name: /sample-/ })).toHaveLength(1);
});

test("restores the selected trash ID and refreshes the list", async () => {
  const item: TrashItem = {
    id: "trash-fixture",
    path: entry.path,
    rule: "keep_expired",
    bytes: 4096,
    moved_at: Date.now(),
  };
  let items = [item];
  const call = vi.fn(async (action: string) => {
    if (action === "storage.report") return report().overview;
    if (action === "storage.trash.list")
      return { items, errors: [], next_offset: null };
    if (action === "storage.trash.restore") items = [];
    return {};
  });
  start(call);
  fireEvent.click(screen.getByRole("button", { name: "Trash" }));
  fireEvent.click(await screen.findByRole("button", { name: "Restore" }));
  const modal = await screen.findByRole("dialog", { name: "Restore item" });
  expect(modal.textContent).toContain(item.path);
  fireEvent.click(within(modal).getByRole("button", { name: "Restore" }));
  expect(await screen.findByText("Trash is empty")).toBeTruthy();
  expect(call).toHaveBeenCalledWith("storage.trash.restore", { id: item.id });
});

test("opens the most recoverable root and distinguishes expiring and unmeasured items", async () => {
  const incomplete: Entry = {
    ...locked,
    physical_bytes: 0,
    logical_bytes: 0,
    file_count: 0,
    complete: false,
  };
  const notice: Entry = {
    ...locked,
    path: "/fixture/notice",
    state: "pending_reclaim",
    reason: "keep_notice",
  };
  const partial: Entry = { ...incomplete, path: "/fixture/partial", ...usage };
  const data = report([entry, notice, incomplete, partial]);
  const selected = data.overview.machines[0];
  Object.assign(selected.roots[0], { complete: false, skipped_active: 1 });
  selected.roots.unshift({
    ...root,
    path: "/larger",
    role: "worker_data",
    usage: { ...usage, physical_bytes: 1_000_000 },
  });
  const call = vi.fn(async (action: string) => {
    if (action === "storage.report") return data.overview;
    if (action === "storage.root_page") return data.page(0);
    return {};
  });
  start(call);
  expect(await screen.findByText("1 eligible for cleanup")).toBeTruthy();
  expect(
    screen.getByRole("button", { name: /Worker workspace.*reclaimable/ }),
  ).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "View eligible items" }));
  expect(
    (screen.getByRole("combobox", { name: "Sort" }) as HTMLSelectElement).value,
  ).toBe("recoverable");
  expect(
    screen.getByText("1 in-use directory excluded from usage"),
  ).toBeTruthy();
  expect(screen.queryByText(/This root report is incomplete/)).toBeNull();
  fireEvent.click(
    await screen.findByRole("button", { name: /Fixture project/ }),
  );
  expect(
    screen.getByRole("button", { name: /notice.*Expiring soon/ }),
  ).toBeTruthy();
  expect(
    screen.getByRole("button", { name: /locked.*Not measured/ }),
  ).toBeTruthy();
  expect(
    screen.getByRole("button", { name: /expired.*Eligible for cleanup/ }),
  ).toBeTruthy();
  expect(
    screen.getByRole("button", { name: /partial.*At least 4.00 KiB/ }),
  ).toBeTruthy();
});

test("backs out when cleanup removes the only entry and links to Trash", async () => {
  const data = report([entry]);
  let cleaned = false;
  const call = vi.fn(async (action: string, args?: { confirm?: string }) => {
    if (action === "storage.report")
      return cleaned ? report([]).overview : data.overview;
    if (action === "storage.root_page")
      return cleaned ? { groups: [], next_offset: null } : data.page(0);
    if (action === "storage.trash.list")
      return { items: [], errors: [], next_offset: null };
    if (action === "storage.clean") {
      if (args?.confirm) {
        cleaned = true;
        return {};
      }
      return {
        dry_run: true,
        items: [
          {
            path: entry.path,
            bytes: 4096,
            rule: entry.reason,
            protected: false,
            confirm: "token",
          },
        ],
      };
    }
    return {};
  });
  start(call);
  await openProject();
  expect(
    screen
      .getByRole("button", { name: /expired.*Eligible/ })
      .getAttribute("aria-expanded"),
  ).toBe("true");
  fireEvent.click(screen.getByRole("button", { name: "Preview cleanup" }));
  fireEvent.click(
    within(await screen.findByRole("dialog")).getByRole("button", {
      name: "Move to Trash",
    }),
  );
  const breadcrumb = screen.getByRole("navigation", {
    name: /Storage hierarchy/,
  });
  await waitFor(() =>
    expect(within(breadcrumb).queryByText("Fixture project")).toBeNull(),
  );
  fireEvent.click(screen.getByRole("button", { name: "View Trash" }));
  expect(await screen.findByText("Trash is empty")).toBeTruthy();
});

test("refreshes an estimate on index change and gives other failures a retry", async () => {
  const data = report();
  const call = vi.fn(async (action: string) =>
    action === "storage.report" ? data.overview : {},
  );
  const measure = vi
    .fn(summarize)
    .mockRejectedValueOnce({ code: "index_changed", message: "Index shifted" })
    .mockRejectedValueOnce({
      code: "unavailable",
      message: "Worker request stalled",
    });
  start(call, measure);
  expect(await screen.findByText("Calculating…")).toBeTruthy();
  expect(
    await screen.findByText("Worker request stalled", {}, { timeout: 3000 }),
  ).toBeTruthy();
  expect(screen.queryByText("Index shifted")).toBeNull();
  expect(
    call.mock.calls.filter(([action]) => action === "storage.report").length,
  ).toBeGreaterThan(1);
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(await screen.findByText("1 eligible for cleanup")).toBeTruthy();
});

test("shows unknown, partial, and complete zero usage accurately in workspace rows", async () => {
  const unmeasured: Entry = {
    ...locked,
    complete: false,
    physical_bytes: 0,
    logical_bytes: 0,
    file_count: 0,
  };
  const measured = {
    ...entry,
    physical_bytes: 0,
    logical_bytes: 0,
    file_count: 0,
  };
  const data = report([unmeasured, entry, measured]);
  start(
    vi.fn(async (action: string) => {
      if (action === "storage.report") return data.overview;
      if (action === "storage.root_page")
        return {
          groups: [
            {
              project: "Unmeasured workspace",
              workspace: null,
              entries: [unmeasured],
            },
            {
              project: "Partial workspace",
              workspace: null,
              entries: [unmeasured, entry],
            },
            {
              project: "Empty workspace",
              workspace: null,
              entries: [measured],
            },
          ],
          next_offset: null,
        };
      return {};
    }),
  );
  fireEvent.click(
    await screen.findByRole("button", { name: /Worker workspace/ }),
  );
  const unmeasuredRow = await screen.findByRole("button", {
    name: /Unmeasured workspace/,
  });
  const partialRow = screen.getByRole("button", { name: /Partial workspace/ });
  const emptyRow = screen.getByRole("button", { name: /Empty workspace/ });
  expect(within(unmeasuredRow).getByText("Not measured")).toBeTruthy();
  expect(within(partialRow).getByText("At least 4.00 KiB")).toBeTruthy();
  expect(within(emptyRow).getByText("0 B")).toBeTruthy();
});

test("explains low disk space cleanup before saving automatic maintenance", async () => {
  const data = report();
  const call = vi.fn(async (action: string) => {
    if (action === "storage.report") return data.overview;
    if (action === "storage.policy")
      return {
        policy: {
          automatic: false,
          allow_request_replay: false,
          keep_notice_days: 7,
          keep_expiry_days: 14,
          archive_days: 14,
          adopted_days: 14,
          trash_days: 7,
          tombstone_days: 90,
          mirror_days: 30,
          log_max_mib: 64,
          log_copies: 3,
          pressure_percent: 15,
          pressure_gib: 20,
        },
      };
    return {};
  });
  start(call);
  fireEvent.click(screen.getByRole("button", { name: "Policy" }));
  fireEvent.click(
    await screen.findByRole("checkbox", {
      name: "Automatic maintenance and disk pressure guard",
    }),
  );
  fireEvent.click(screen.getByRole("button", { name: "Save storage policy" }));
  const confirmation = await screen.findByRole("dialog", {
    name: "Save storage policy",
  });
  expect(confirmation.textContent).toContain(
    "Expired items move to Trash automatically.",
  );
  expect(confirmation.textContent).toContain(
    "have been idle for more than 1 hour",
  );
  expect(confirmation.textContent).toContain(
    "Pinned and retained items are protected from early cleanup",
  );
  expect(call).not.toHaveBeenCalledWith(
    "storage.policy",
    expect.objectContaining({ policy: expect.anything() }),
  );
});
