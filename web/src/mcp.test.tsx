// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, expect, it, vi } from "vitest";
import { Mcp } from "./mcp";
const { request } = vi.hoisted(() => ({ request: vi.fn() }));
vi.mock("./api", () => ({ api: request, query: () => "tenant_id=owned", labels: {}, short: (s: string) => s }));
vi.mock("./context", () => ({ useWorkspace: () => ({ tenant: "owned", revision: 0, refresh: vi.fn(), notify: vi.fn() }) }));
vi.mock("./components", async () => {
  const actual = await vi.importActual<typeof import("./components")>("./components");
  return { ...actual, useAsync: () => ({ data: { servers: [], bundles: [], objects: [{ id: "owned-token-object", version: 3, namespace: "OWNED", variable: "OWNED_TOKEN", is_empty: false }] } }) };
});
let root: ReturnType<typeof createRoot> | undefined;
afterEach(async () => { if (root) await act(() => root!.unmount()); document.body.innerHTML = ""; vi.clearAllMocks(); });
it("reuses a saved MCP identity when installation fails, preserving a reviewable editable configuration", async () => {
  (globalThis as any).IS_REACT_ACT_ENVIRONMENT = true;
  const saves: any[] = [];
  request.mockImplementation(async (path: string, _method: string, body: any) => {
    if (path === "/v1/operator/mcp") { saves.push(body); return { id: "saved-server", version: saves.length }; }
    throw new Error("Owned installation failure");
  });
  const host = document.createElement("div"); document.body.append(host); root = createRoot(host);
  await act(() => root!.render(<Mcp />));
  await act(() => (host.querySelector("button") as HTMLButtonElement).click());
  const form = document.querySelector("form")!;
  await act(() => { form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })); });
  expect(document.body.textContent).toContain("Owned installation failure");
  expect(document.querySelector('[role="dialog"]')).not.toBeNull();
  await act(() => { form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })); });
  expect(saves[0].id).toBeNull();
  expect(saves[1].id).toBe("saved-server");
  expect(saves[1].expected_version).toBe(1);
  expect(document.querySelector('input[type="password"]')).toBeNull();
});
it("selects an exact credential object version without sending the source bundle selector", async () => {
  (globalThis as any).IS_REACT_ACT_ENVIRONMENT = true;
  const saves: any[] = [];
  request.mockImplementation(async (_path: string, _method: string, body: any) => { saves.push(body); return { id: "saved", version: 1 }; });
  const host = document.createElement("div"); document.body.append(host); root = createRoot(host);
  await act(() => root!.render(<Mcp />));
  await act(() => (host.querySelector("button") as HTMLButtonElement).click());
  await act(() => (Array.from(document.querySelectorAll("button")).find(b => b.textContent === "변수 연결 추가") as HTMLButtonElement).click());
  const selector = Array.from(document.querySelectorAll("select")).find(s => Array.from(s.options).some(o => o.value === "owned-token-object"))!;
  await act(() => { selector.value = "owned-token-object"; selector.dispatchEvent(new Event("change", { bubbles: true })); });
  await act(() => { document.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })); });
  const binding = saves[0].spec.environment[0];
  expect(binding.object_id).toBe("owned-token-object");
  expect(binding.version).toBe(3);
  expect(binding).not.toHaveProperty("bundle_id");
  expect(binding).not.toHaveProperty("variable");
});
