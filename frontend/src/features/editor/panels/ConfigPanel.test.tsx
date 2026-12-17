import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it } from "vitest";
import { ConfigPanel } from "@/features/editor/panels/ConfigPanel";
import {
  NODE_DEFINITIONS,
  createNodeData,
} from "@/lib/nodeDefinitions";
import { useFlowStore } from "@/stores/flowStore";
import { useUIStore } from "@/stores/uiStore";
import type { Z8NodeData } from "@/types/flow";
import type { Node } from "@xyflow/react";

const initialFlowState = useFlowStore.getState();
const initialUIState = useUIStore.getState();

afterEach(() => {
  useFlowStore.setState(initialFlowState, true);
  useUIStore.setState(initialUIState, true);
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

  return renderToStaticMarkup(createElement(ConfigPanel));
}

describe("Resonate config form", () => {
  it("shows invoke fields and requires its bearer token to come from the workspace vault", () => {
    const markup = renderConfigPanel("resonate");

    expect(markup).toContain("Invoke");
    expect(markup).toContain("Server Url");
    expect(markup).toContain("Function");
    expect(markup).toContain("Group");
    expect(markup).toContain("Args");
    expect(markup).toContain('aria-label="Resonate bearer token"');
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
    expect(markup).toContain('aria-label="Webhook authentication token"');
  });
});
