import { type UserInfo, type Workspace, authService } from "@/api/auth";
import {
  setActiveWorkspaceHeader,
  setWorkspaceMismatchHandler,
} from "@/api/client";
import { reconnectEngineSocket } from "@/hooks/useEngineSocket";
import { extractErrorMessage } from "@/lib/extractError";
import { useFlowListStore } from "@/stores/flowListStore";
import { useFlowStore } from "@/stores/flowStore";
import { create } from "zustand";

interface AuthState {
  user: UserInfo | null;
  workspaces: Workspace[];
  loading: boolean;
  error: string | null;
  /** True once the initial session check (/auth/me) has completed. */
  initialized: boolean;
  switching: boolean;

  login: (email: string, password: string) => Promise<void>;
  register: (
    email: string,
    username: string,
    password: string,
  ) => Promise<void>;
  logout: () => Promise<void>;
  checkAuth: () => Promise<void>;
  resync: () => Promise<void>;
  clearError: () => void;
  loadWorkspaces: () => Promise<void>;
  /** Switch the session's workspace, then drop all workspace-bound state. */
  switchWorkspace: (workspaceId: string) => Promise<void>;
  /** Switch to the workspace owning `flowId`. Resolves true if the active
   *  workspace changed; rejects (404) when the user is not a member. */
  switchForFlow: (flowId: string) => Promise<boolean>;
}

/** Flow/vault/socket state belongs to one workspace: clear it so pages
 *  refetch under the new session. */
function resetWorkspaceState() {
  useFlowStore.getState().clear();
  useFlowListStore.getState().reset();
  reconnectEngineSocket();
}

function applyUser(user: UserInfo | null) {
  setActiveWorkspaceHeader(user?.active_workspace_id ?? null);
}

// The session lives in an HttpOnly cookie set by the server (SEC-009); the
// token is never stored in JS. Auth state is derived from /auth/me instead.
export const useAuthStore = create<AuthState>((set, get) => ({
  user: null,
  workspaces: [],
  loading: false,
  error: null,
  initialized: false,
  switching: false,

  login: async (email, password) => {
    set({ loading: true, error: null });
    try {
      const res = await authService.login(email, password);
      applyUser(res.user);
      set({ user: res.user, loading: false, initialized: true });
    } catch (err: unknown) {
      const msg = await extractErrorMessage(err, "Login failed");
      set({ error: msg, loading: false });
    }
  },

  register: async (email, username, password) => {
    set({ loading: true, error: null });
    try {
      const res = await authService.register(email, username, password);
      applyUser(res.user);
      set({ user: res.user, loading: false, initialized: true });
    } catch (err: unknown) {
      const msg = await extractErrorMessage(err, "Registration failed");
      set({ error: msg, loading: false });
    }
  },

  logout: async () => {
    try {
      await authService.logout();
    } catch {
      // Clear local state even if the network call fails.
    }
    applyUser(null);
    set({ user: null, workspaces: [] });
  },

  checkAuth: async () => {
    try {
      // Missing/invalid sessions return { user: null }; deleted users return 401.
      const { user } = await authService.session();
      applyUser(user);
      set({ user, initialized: true });
    } catch {
      // A deleted user or failed session probe clears local auth state.
      applyUser(null);
      set({ user: null, initialized: true });
    }
  },

  resync: async () => {
    resetWorkspaceState();
    await get().checkAuth();
    await get().loadWorkspaces();
  },

  clearError: () => set({ error: null }),

  loadWorkspaces: async () => {
    try {
      const { workspaces } = await authService.workspaces();
      set({ workspaces });
    } catch {
      set({ workspaces: [] });
    }
  },

  switchWorkspace: async (workspaceId) => {
    if (get().switching) return;
    set({ switching: true });
    try {
      const res = await authService.switchWorkspace(workspaceId);
      resetWorkspaceState();
      set({ user: res.user });
      applyUser(res.user);
      channel?.postMessage("session-changed");
      await get().loadWorkspaces();
    } finally {
      set({ switching: false });
    }
  },

  switchForFlow: async (flowId) => {
    const before = get().user?.active_workspace_id;
    const res = await authService.switchForFlow(flowId);
    if (res.user.active_workspace_id === before) return false;
    resetWorkspaceState();
    set({ user: res.user });
    applyUser(res.user);
    channel?.postMessage("session-changed");
    return true;
  },
}));

const channel =
  typeof BroadcastChannel === "undefined"
    ? null
    : new BroadcastChannel("z8-auth");
if (channel) {
  channel.onmessage = () => void useAuthStore.getState().resync();
}
setWorkspaceMismatchHandler(() => void useAuthStore.getState().resync());
