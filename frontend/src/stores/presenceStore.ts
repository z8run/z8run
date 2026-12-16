import type { FlowPresenceUser } from "@/lib/schemas";
import { create } from "zustand";

interface PresenceState {
  usersByFlow: Record<string, FlowPresenceUser[]>;
  setUsers: (flowId: string, users: FlowPresenceUser[]) => void;
  clearAll: () => void;
}

export const usePresenceStore = create<PresenceState>((set) => ({
  usersByFlow: {},
  setUsers: (flowId, users) =>
    set((state) => {
      if (users.length === 0) {
        const usersByFlow = { ...state.usersByFlow };
        delete usersByFlow[flowId];
        return { usersByFlow };
      }
      return { usersByFlow: { ...state.usersByFlow, [flowId]: users } };
    }),
  clearAll: () => set({ usersByFlow: {} }),
}));
