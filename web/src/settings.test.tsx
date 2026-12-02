// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, expect, it, vi } from "vitest";
const { request, workspace } = vi.hoisted(() => ({ request: vi.fn(), workspace: {
  tenant: "owned", revision: 1, connection: "saved-registration", providers: [{ id: "saved-registration", kind: "chatgpt_oauth", generation: 7, status: "connected" }],
  setConnection: vi.fn(), refreshProviders: vi.fn(), notify: vi.fn(), models: [], model: "", setModel: vi.fn(),
} }));
vi.mock("./api", async (original) => ({ ...(await original<any>()), api: request }));
vi.mock("./context", () => ({ useWorkspace: () => workspace }));
vi.mock("./components", async (original) => ({ ...(await original<any>()), useAsync: () => ({}) }));
import { Settings } from "./governance";
let root: ReturnType<typeof createRoot>;
afterEach(async () => { await act(() => root?.unmount()); document.body.innerHTML = ""; vi.clearAllMocks(); });
async function mount() {
  (globalThis as any).IS_REACT_ACT_ENVIRONMENT = true;
  const host = document.createElement("div"); document.body.append(host); root = createRoot(host);
  await act(() => root.render(<Settings />));
}
async function click(text: string) { await act(async () => { (Array.from(document.querySelectorAll("button")).find(b => b.textContent === text) as HTMLButtonElement).click(); }); }
it("reauthorizes the saved registration, clears stale refresh errors and selects the completed connection", async () => {
  request.mockImplementation(async (path: string) => {
    if (path.endsWith("/refresh")) throw new Error("owned expired grant");
    if (path === "/v1/auth/start") return { attempt_id: "owned-attempt", authorize_url: "https://auth.openai.com/owned" };
    return { status: "connected", connection_id: "saved-registration" };
  });
  await mount(); await click("토큰 갱신");
  expect(document.querySelector('[role="alert"]')?.textContent).toContain("owned expired grant");
  await click("ChatGPT 다시 연결");
  expect(request).toHaveBeenCalledWith("/v1/auth/start", "POST", { connection_id: "saved-registration" });
  expect(document.querySelector('[role="alert"]')).toBeNull();
  await click("연결 확인");
  expect(workspace.setConnection).toHaveBeenCalledWith("saved-registration");
  expect(document.querySelectorAll(".provider-row")).toHaveLength(1);
});
it("requests a fresh registration only through the explicit different-account action", async () => {
  request.mockResolvedValue({ attempt_id: "owned-new", authorize_url: "https://auth.openai.com/owned" });
  await mount(); await click("다른 ChatGPT 계정 추가");
  expect(request).toHaveBeenCalledWith("/v1/auth/start", "POST", { new_account: true });
});
