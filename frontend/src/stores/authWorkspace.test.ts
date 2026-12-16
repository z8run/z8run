import { api, setActiveWorkspaceHeader } from "@/api/client";
import {
  canEdit,
  loginUrl,
  safeReturnTo,
  ssoErrorMessage,
} from "@/lib/returnTo";
import { UserInfoSchema, WorkspaceListResponseSchema } from "@/lib/schemas";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useAuthStore } from "./authStore";
import { useFlowListStore } from "./flowListStore";

const WS_A = "11111111-1111-4111-8111-111111111111";
const WS_B = "22222222-2222-4222-8222-222222222222";
const FLOW = "0197a0b6-e5aa-7000-8000-0123456789ab";

const user = (ws: string, role: string | null) => ({
  id: "u1",
  email: "a@b.c",
  username: "a",
  roles: ["user"],
  active_workspace_id: ws,
  workspace_role: role,
});

type WorkspaceTestUser = {
  id: string;
  email: string;
  username: string;
  roles: string[];
  active_workspace_id: string;
  workspace_role: string | null;
};

const svc = vi.hoisted(() => ({
  session: vi.fn(),
  workspaces: vi.fn(),
  switchWorkspace: vi.fn(),
  switchForFlow: vi.fn(),
}));

const flowsApi = vi.hoisted(() => ({
  list: vi.fn(),
  create: vi.fn(),
  delete: vi.fn(),
}));
vi.mock("@/api/auth", () => ({ authService: svc }));
vi.mock("@/api/flows", () => ({ flowsApi }));
const reconnect = vi.hoisted(() => vi.fn());
vi.mock("@/hooks/useEngineSocket", () => ({
  reconnectEngineSocket: reconnect,
}));

describe("safe return_to", () => {
  it("keeps only / and /flow/{uuid}", () => {
    expect(safeReturnTo("/")).toBe("/");
    expect(safeReturnTo(`/flow/${FLOW}`)).toBe(`/flow/${FLOW}`);
    for (const bad of [
      "//evil.com",
      "https://evil.com",
      "/\\evil.com",
      "/vault",
      "/flow/abc",
      `/flow/${FLOW}/x`,
      `/flow/${FLOW}?a=1`,
      "",
      null,
    ]) {
      expect(safeReturnTo(bad)).toBeNull();
    }
  });

  it("builds login URLs only with safe paths", () => {
    expect(loginUrl(`/flow/${FLOW}`)).toBe(
      `/login?return_to=${encodeURIComponent(`/flow/${FLOW}`)}`,
    );
    expect(loginUrl("/vault")).toBe("/login");
  });
});

describe("SSO error messages", () => {
  it("maps known callback codes and ignores unknown ones", () => {
    expect(ssoErrorMessage("denied")).toBe("Single sign-on was cancelled.");
    expect(ssoErrorMessage("conflict")).toContain(
      "already belongs to another account",
    );
    expect(ssoErrorMessage("failed")).toBe(
      "Single sign-on failed. Please try again.",
    );
    expect(ssoErrorMessage("other")).toBeNull();
    expect(ssoErrorMessage(null)).toBeNull();
  });
});

describe("workspace contract", () => {
  it("parses user payload and workspace list", () => {
    expect(UserInfoSchema.parse(user(WS_A, "viewer")).workspace_role).toBe(
      "viewer",
    );
    expect(() =>
      UserInfoSchema.parse({
        ...user(WS_A, "viewer"),
        active_workspace_id: undefined,
      }),
    ).toThrow();
    expect(() => UserInfoSchema.parse(user(WS_A, "admin"))).toThrow();
    expect(
      WorkspaceListResponseSchema.parse({
        workspaces: [{ id: WS_A, name: "Mine", role: "owner" }],
      }).workspaces[0]?.role,
    ).toBe("owner");
  });

  it("allows mutation only for owner/editor", () => {
    expect(canEdit("owner")).toBe(true);
    expect(canEdit("editor")).toBe(true);
    expect(canEdit("viewer")).toBe(false);
    expect(canEdit(null)).toBe(false);
  });
});

describe("workspace switching", () => {
  beforeEach(() => {
    for (const f of Object.values(svc)) f.mockReset();
    flowsApi.list.mockReset();
    flowsApi.create.mockReset();
    flowsApi.delete.mockReset();
    setActiveWorkspaceHeader(null);
    reconnect.mockReset();
    useAuthStore.setState({
      user: user(WS_A, "owner") as never,
      workspaces: [],
    });
    useFlowListStore.getState().reset();
    useFlowListStore.setState({ flows: [{ id: "f" } as never] });
  });

  it("uses the switch response, clears flow state, and reconnects the socket", async () => {
    svc.switchWorkspace.mockResolvedValue({ user: user(WS_B, "viewer") });
    svc.workspaces.mockResolvedValue({
      workspaces: [{ id: WS_B, name: "B", role: "viewer" }],
    });

    await useAuthStore.getState().switchWorkspace(WS_B);

    expect(svc.switchWorkspace).toHaveBeenCalledWith(WS_B);
    expect(svc.session).not.toHaveBeenCalled();
    expect(useAuthStore.getState().user?.workspace_role).toBe("viewer");
    expect(useAuthStore.getState().workspaces).toHaveLength(1);
    expect(useFlowListStore.getState().flows).toEqual([]);
    expect(reconnect).toHaveBeenCalledOnce();
  });

  it("changes nothing when the switch is refused", async () => {
    svc.switchWorkspace.mockRejectedValue(new Error("403"));
    await expect(
      useAuthStore.getState().switchWorkspace(WS_B),
    ).rejects.toThrow();
    expect(useAuthStore.getState().user?.active_workspace_id).toBe(WS_A);
    expect(useFlowListStore.getState().flows).toHaveLength(1);
    expect(reconnect).not.toHaveBeenCalled();
  });

  it("deep link: reports a change only when the workspace differs", async () => {
    svc.switchForFlow.mockResolvedValueOnce({ user: user(WS_A, "owner") });
    expect(await useAuthStore.getState().switchForFlow(FLOW)).toBe(false);
    expect(reconnect).not.toHaveBeenCalled();

    svc.switchForFlow.mockResolvedValueOnce({ user: user(WS_B, "editor") });
    expect(await useAuthStore.getState().switchForFlow(FLOW)).toBe(true);
    expect(svc.session).not.toHaveBeenCalled();
    expect(useAuthStore.getState().user?.active_workspace_id).toBe(WS_B);
    expect(reconnect).toHaveBeenCalledOnce();
  });

  it("deep link to a foreign flow rejects and keeps the workspace", async () => {
    svc.switchForFlow.mockRejectedValue(new Error("404"));
    await expect(useAuthStore.getState().switchForFlow(FLOW)).rejects.toThrow();
    expect(useAuthStore.getState().user?.active_workspace_id).toBe(WS_A);
  });
  it("ignores a flow list response that arrives after reset", async () => {
    let finish!: (result: { flows: { id: string }[] }) => void;
    flowsApi.list.mockReturnValue(
      new Promise<{ flows: { id: string }[] }>((resolve) => {
        finish = resolve;
      }),
    );
    const pending = useFlowListStore.getState().fetchFlows();
    useFlowListStore.getState().reset();
    finish({ flows: [{ id: "stale" }] });
    await pending;
    expect(useFlowListStore.getState().flows).toEqual([]);
  });

  it("ignores overlapping workspace switches", async () => {
    let finish!: (result: { user: WorkspaceTestUser }) => void;
    const pending = new Promise<{ user: WorkspaceTestUser }>((resolve) => {
      finish = resolve;
    });
    svc.switchWorkspace.mockReturnValue(pending);
    svc.workspaces.mockResolvedValue({ workspaces: [] });

    const first = useAuthStore.getState().switchWorkspace(WS_B);
    expect(useAuthStore.getState().switching).toBe(true);
    await useAuthStore.getState().switchWorkspace(WS_A);
    expect(svc.switchWorkspace).toHaveBeenCalledOnce();
    finish({ user: user(WS_B, "viewer") });
    await first;
    expect(useAuthStore.getState().switching).toBe(false);
  });

  it("sends the hydrated active workspace on API requests", async () => {
    svc.session.mockResolvedValue({ user: user(WS_B, "viewer") });
    await useAuthStore.getState().checkAuth();
    let requestHeaders: Headers | undefined;
    const requestApi = api.extend({
      prefixUrl: "http://localhost/api/v1",
      fetch: async (input, init) => {
        requestHeaders = new Request(input, init).headers;
        return new Response("{}", { status: 200 });
      },
    });

    await requestApi.get("flows").json();
    expect(requestHeaders?.get("x-z8-workspace")).toBe(WS_B);
  });

  it("resyncs the session after a workspace mismatch response", async () => {
    svc.session.mockResolvedValue({ user: user(WS_B, "viewer") });
    svc.workspaces.mockResolvedValue({ workspaces: [] });
    await useAuthStore.getState().checkAuth();
    svc.session.mockClear();
    const requestApi = api.extend({
      prefixUrl: "http://localhost/api/v1",
      fetch: async () =>
        new Response("{}", {
          status: 409,
          headers: { "x-z8-workspace-mismatch": "1" },
        }),
    });

    await expect(requestApi.get("flows")).rejects.toThrow();
    await vi.waitFor(() => expect(svc.session).toHaveBeenCalledOnce());
    expect(svc.workspaces).toHaveBeenCalledOnce();
  });
});
