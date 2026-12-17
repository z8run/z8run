// @vitest-environment happy-dom
import { ConfigPanel } from "@/features/editor/panels/ConfigPanel";
import { NODE_DEFINITIONS, createNodeData } from "@/lib/nodeDefinitions";
import { useFlowStore } from "@/stores/flowStore";
import { useUIStore } from "@/stores/uiStore";
import type { Z8NodeData } from "@/types/flow";
import type { Node } from "@xyflow/react";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { refetchVaultKeys } = vi.hoisted(() => ({
  refetchVaultKeys: async () => {},
}));

vi.mock("@/hooks/useVaultKeys", () => ({
  useVaultKeys: () => ({
    keys: [],
    loading: false,
    error: null,
    refetch: refetchVaultKeys,
    setError: () => {},
  }),
}));

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
});

const initialFlowState = useFlowStore.getState();
const initialUIState = useUIStore.getState();

afterEach(() => {
  useFlowStore.setState(initialFlowState, true);
  useUIStore.setState(initialUIState, true);
  vi.unstubAllGlobals();
});

function renderConfigPanel(
  nodeType: string,
  configOverrides: Record<string, unknown> = {},
) {
  const definition = NODE_DEFINITIONS.find((node) => node.type === nodeType);
  if (!definition) throw new Error(`Missing node definition: ${nodeType}`);

  const id = "config-test-node";
  const data = createNodeData(definition);
  const node: Node<Z8NodeData> = {
    id,
    type: "z8node",
    position: { x: 0, y: 0 },
    data: {
      ...data,
      config: { ...data.config, ...configOverrides },
    },
  };
  useFlowStore.setState({ nodes: [node] });
  useUIStore.setState({ configPanelOpen: true, selectedNodeId: id });

  const container = document.createElement("div");
  const root = createRoot(container);
  try {
    act(() => root.render(createElement(ConfigPanel)));
    return container.innerHTML;
  } finally {
    act(() => root.unmount());
    container.remove();
  }
}

describe("Resonate config form", () => {
  it("shows invoke fields and requires its bearer token to come from the workspace vault", () => {
    const markup = renderConfigPanel("resonate");

    expect(markup).toContain("Invoke");
    expect(markup).toContain("Server Url");
    expect(markup).toContain("Function");
    expect(markup).toContain("Group");
    expect(markup).toContain("Args");
    expect(markup).toContain(
      'aria-label="Resonate bearer token: select from vault"',
    );
    expect(markup).toContain("Select credential...");
    expect(markup).not.toContain("Manual");
    expect(markup).not.toContain("Promise Id");
    expect(markup).not.toContain("Resolution");
  });

  it("shows resolve fields instead of invoke-only configuration", () => {
    const markup = renderConfigPanel("resonate", { action: "resolve" });

    expect(markup).toContain("Promise Id");
    expect(markup).toContain("Value");
    expect(markup).toContain("Resolution");
    expect(markup).toContain("Resolved");
    expect(markup).toContain("Rejected");
    expect(markup).not.toContain("Function");
    expect(markup).not.toContain("Group");
    expect(markup).not.toContain("Args");
  });
});

describe("ZEN decision config form", () => {
  it("uses JSON editors for JDM and context with save validation guidance", () => {
    const markup = renderConfigPanel("zen_decision");

    expect(markup).toContain("Decision");
    expect(markup).toContain("Context");
    expect(markup).toContain("Validated with ZEN on save and execution");
    expect(markup).toContain('aria-label="ZEN decision decision"');
    expect(markup).toContain('aria-label="ZEN decision context"');
  });
});

describe("Duckle config form", () => {
  it("uses a vault-only bearer field and an object-valued JSON params editor", () => {
    const markup = renderConfigPanel("duckle");

    expect(markup).toContain("Server Url");
    expect(markup).toContain("Bearer Token");
    expect(markup).toContain("pipelines/orders_etl.json");
    expect(markup).toContain("Params");
    expect(markup).toContain("Values support {payload.path} templates.");
    expect(markup).toContain(
      'aria-label="Duckle bearer token: select from vault"',
    );
    expect(markup).toContain('aria-label="Duckle params JSON"');
    expect(markup).not.toContain("Manual");
  });
});

describe("Flyte 2 config form", () => {
  it("shows pinned-task fields and requires a workspace-vault bearer token", () => {
    const markup = renderConfigPanel("flyte2");

    expect(markup).toContain("Server Url");
    expect(markup).toContain("Task Name");
    expect(markup).toContain("Task Version");
    expect(markup).toContain("Inputs");
    expect(markup).toContain(
      "Wait for the Flyte run and resume downstream nodes",
    );
    expect(markup).toContain(
      'aria-label="Flyte 2 bearer token: select from vault"',
    );
    expect(markup).not.toContain("Manual");
  });
});

describe("replay-protected webhook auth form", () => {
  it("offers HMAC-SHA256 replay protection and explains its signed headers", () => {
    const markup = renderConfigPanel("webhook-trigger", {
      authType: "hmac-sha256-replay",
    });

    expect(markup).toContain("HMAC-SHA256 with replay protection");
    expect(markup).toContain("X-Z8-Timestamp");
    expect(markup).toContain("X-Z8-Nonce");
    expect(markup).toContain("X-Z8-Signature");
    expect(markup).toContain(
      "timestamp + newline + nonce + newline + raw body",
    );
    expect(markup).toContain("HMAC-SHA256 secret key");
    expect(markup).toContain('aria-label="Webhook auth token"');
  });
});
