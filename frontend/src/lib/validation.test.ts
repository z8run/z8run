import { describe, expect, it } from "vitest";
import { AuthProvidersSchema } from "./schemas";
import {
  assertCreatedFlow,
  assertFlowList,
  assertStartResponse,
  parseEngineEvent,
  parseFlowPresenceEvent,
} from "./validation";

const flow = {
  id: "01a0b6e5",
  name: "Demo",
  description: "",
  status: "completed",
  last_run_at: null,
  nodes: 4,
  edges: 2,
  created_at: "2026-09-19T00:00:00Z",
  updated_at: "2026-09-19T00:00:00Z",
  revision: 1,
  updated_by: null,
};

describe("flow list", () => {
  it("accepts the backend shape", () => {
    expect(assertFlowList({ flows: [flow], total: 1 }).flows[0]?.id).toBe(
      "01a0b6e5",
    );
  });

  it.each([
    ["not an object", null],
    ["flows not an array", { flows: {} }],
    ["entry without id", { flows: [{ ...flow, id: undefined }] }],
    ["nodes as text", { flows: [{ ...flow, nodes: "4" }] }],
    ["bad last_run_at", { flows: [{ ...flow, last_run_at: 5 }] }],
  ])("rejects %s", (_, value) => {
    expect(() => assertFlowList(value)).toThrow(/Invalid flow list/);
  });
});

describe("create / import", () => {
  it("needs a non-empty id to navigate to", () => {
    expect(assertCreatedFlow({ id: "x", name: "n" }).id).toBe("x");
    expect(() => assertCreatedFlow({ id: "" })).toThrow();
    expect(() => assertCreatedFlow({ name: "n" })).toThrow();
  });
});

describe("start", () => {
  const revision = "0198a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
  const ok = {
    flow_id: "f",
    status: "deployed",
    deployment_revision_id: revision,
    node_map: { t: "4c21a861" },
    routes: [{ method: "POST", path: "/hook/f/echo" }],
  };

  it("accepts deployed and running responses", () => {
    expect(assertStartResponse(ok).node_map.t).toBe("4c21a861");
    expect(assertStartResponse(ok).deployment_revision_id).toBe(revision);
    expect(
      assertStartResponse({
        ...ok,
        status: "running",
        trace_id: "tr",
        routes: undefined,
        deployment_revision_id: undefined,
      }).status,
    ).toBe("running");
  });

  it("rejects a node map that doesn't map ids to ids", () => {
    expect(() => assertStartResponse({ ...ok, node_map: { t: 1 } })).toThrow(
      /node_map/,
    );
    expect(() => assertStartResponse({ ...ok, node_map: [] })).toThrow();
    expect(() =>
      assertStartResponse({ ...ok, deployment_revision_id: "not-a-uuid" }),
    ).toThrow(/deployment_revision_id/);
    expect(() =>
      assertStartResponse({ ...ok, routes: [{ method: 1 }] }),
    ).toThrow(/routes/);
  });
});

describe("engine events", () => {
  it("parses well-formed events, known or not", () => {
    const e = parseEngineEvent(
      JSON.stringify({ type: "flow_stopped", flow_id: "f", duration_ms: 12 }),
    );
    expect(e?.type).toBe("flow_stopped");
    expect(
      parseEngineEvent(JSON.stringify({ type: "future_event" }))?.type,
    ).toBe("future_event");
  });

  it.each([
    ["not JSON", "{oops"],
    ["not a string", 42],
    ["an array", "[1]"],
    ["no type", JSON.stringify({ flow_id: "f" })],
    ["numeric node_id", JSON.stringify({ type: "node_started", node_id: 7 })],
    [
      "text duration",
      JSON.stringify({ type: "flow_completed", duration_ms: "5" }),
    ],
    ["non-boolean done", JSON.stringify({ type: "stream_chunk", done: "yes" })],
  ])("drops %s", (_, raw) => {
    expect(parseEngineEvent(raw)).toBeNull();
  });
});

describe("flow presence events", () => {
  const raw = JSON.stringify({
    type: "flow_presence",
    flow_id: "018f8d7e-8b4a-7c11-9ab2-123456789abc",
    users: [
      {
        user_id: "018f8d7e-8b4a-7c11-9ab2-123456789abd",
        username: "alice",
      },
    ],
  });

  it("parses presence without treating it as an engine log event", () => {
    expect(parseFlowPresenceEvent(raw)?.users[0]?.username).toBe("alice");
    expect(parseEngineEvent(raw)).toBeNull();
  });

  it("drops malformed presence messages", () => {
    expect(
      parseFlowPresenceEvent(
        JSON.stringify({ type: "flow_presence", flow_id: "bad", users: [] }),
      ),
    ).toBeNull();
  });
});

describe("schemas", () => {
  it("accepts a signed-out session and rejects a malformed user", async () => {
    const { assertSessionResponse } = await import("./validation");
    expect(assertSessionResponse({ user: null }).user).toBeNull();
    expect(() => assertSessionResponse({ user: { id: 1 } })).toThrow(
      /Invalid session response/,
    );
  });

  it("keeps fields the server adds later", () => {
    const list = assertFlowList({
      flows: [{ ...flow, tags: ["chain:1"] }],
      total: 1,
    });
    expect((list.flows[0] as Record<string, unknown>).tags).toEqual([
      "chain:1",
    ]);
  });

  it("normalizes plugin entries", async () => {
    const { PluginEntrySchema } = await import("./schemas");
    const entry = PluginEntrySchema.parse({
      type: "echo",
      inputs: [{ id: "in", name: "in", type: "table" }],
    });
    expect(entry.inputs[0]?.type).toBe("any");
    expect(entry.inputs[0]?.required).toBe(false);
    expect(entry.outputs).toEqual([]);
    expect(entry.defaultConfig).toEqual({});
    expect(PluginEntrySchema.safeParse({ type: "" }).success).toBe(false);
  });
});

describe("auth providers", () => {
  it("parses login modes", () => {
    const parsed = AuthProvidersSchema.parse({
      oidc_enabled: true,
      local_enabled: false,
      oidc_button_label: "Sign in with Keycloak",
    });
    expect(parsed.local_enabled).toBe(false);
    expect(parsed.oidc_button_label).toBe("Sign in with Keycloak");
  });

  it("rejects a response without local_enabled", () => {
    expect(() =>
      AuthProvidersSchema.parse({
        oidc_enabled: false,
        oidc_button_label: null,
      }),
    ).toThrow();
  });
});
