// @vitest-environment jsdom
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  within,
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
  pending: 0,
});

function start(call: ReturnType<typeof vi.fn>) {
  render(
    <StoragePage
      onSettings={vi.fn()}
      call={call as StorageCall}
      summarize={summarize}
    />,
  );
}
function report(entries = [entry, locked]) {
  const fixture = { ...root, entry_count: entries.length };
  return {
    overview: { machines: [{ ...machine, roots: [fixture] }], errors: [] },
    page: (offset: number) => ({
      machines: [
        {
          ...machine,
          roots: [
            {
              ...fixture,
              groups: [
                {
                  project: "Fixture project",
                  workspace: null,
                  entries: entries.slice(offset, offset + 100),
                },
              ],
              next_offset: offset + 100 < entries.length ? offset + 100 : null,
            },
          ],
        },
      ],
      errors: [],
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
      if (action === "storage.report")
        return args?.root ? data.page(0) : data.overview;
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
  expect(await screen.findByText("Action completed")).toBeTruthy();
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
        ? args?.root
          ? data.page(args.offset ?? 0)
          : data.overview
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
