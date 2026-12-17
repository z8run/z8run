/**
 * Schemas for the data the app receives from the server (R-09).
 *
 * Each response type is derived from its schema (`z.infer`), so the checks
 * and the types can't drift apart. Objects are "loose": fields the server
 * adds later pass through untouched instead of being stripped.
 */

import { z } from "zod";

// ── Auth ─────────────────────────────────────────────────

export const WorkspaceRoleSchema = z.enum(["owner", "editor", "viewer"]);
export type WorkspaceRole = z.infer<typeof WorkspaceRoleSchema>;

export const UserInfoSchema = z.looseObject({
  id: z.string(),
  email: z.string(),
  username: z.string(),
  roles: z.array(z.string()),
  /** Signed workspace of the session. */
  active_workspace_id: z.string(),
  /** Live role in the active workspace; null once membership was removed. */
  workspace_role: WorkspaceRoleSchema.nullable(),
});
export type UserInfo = z.infer<typeof UserInfoSchema>;

/** Login/register body. The session token is NOT here: it lives only in
 *  the HttpOnly cookie (A-09). */
export const AuthResponseSchema = z.looseObject({ user: UserInfoSchema });
export type AuthResponse = z.infer<typeof AuthResponseSchema>;

export const AuthProvidersSchema = z.looseObject({
  oidc_enabled: z.boolean(),
  local_enabled: z.boolean(),
  oidc_button_label: z.string().nullable(),
});
export type AuthProviders = z.infer<typeof AuthProvidersSchema>;

/** Session probe: always 200, `user` is null when signed out. */
export const SessionResponseSchema = z.looseObject({
  user: UserInfoSchema.nullable(),
});
export type SessionResponse = z.infer<typeof SessionResponseSchema>;

export const WorkspaceSchema = z.looseObject({
  id: z.string(),
  name: z.string(),
  role: WorkspaceRoleSchema,
});
export type Workspace = z.infer<typeof WorkspaceSchema>;

export const WorkspaceListResponseSchema = z.looseObject({
  workspaces: z.array(WorkspaceSchema),
});
export type WorkspaceListResponse = z.infer<typeof WorkspaceListResponseSchema>;

export const GroupMappingRoleSchema = z.enum(["editor", "viewer"]);
export type GroupMappingRole = z.infer<typeof GroupMappingRoleSchema>;

export const GroupMappingSchema = z.looseObject({
  id: z.string(),
  oidc_group: z.string(),
  role: GroupMappingRoleSchema,
  created_at: z.string(),
});
export type GroupMapping = z.infer<typeof GroupMappingSchema>;

export const GroupMappingListSchema = z.looseObject({
  mappings: z.array(GroupMappingSchema),
});

export const WorkspaceMemberSchema = z.looseObject({
  user_id: z.string(),
  email: z.string(),
  username: z.string(),
  role: WorkspaceRoleSchema,
  source: z.enum(["manual", "oidc_group"]),
});
export type WorkspaceMember = z.infer<typeof WorkspaceMemberSchema>;

export const WorkspaceMemberListSchema = z.looseObject({
  members: z.array(WorkspaceMemberSchema),
});

export const InviteSchema = z.looseObject({
  id: z.string(),
  role: GroupMappingRoleSchema,
  invited_email: z.string().nullable(),
  max_uses: z.number().nullable(),
  uses_count: z.number(),
  expires_at: z.string(),
  created_at: z.string(),
  status: z.enum(["active", "expired", "revoked", "exhausted"]),
});
export type Invite = z.infer<typeof InviteSchema>;

export const InviteListSchema = z.looseObject({
  invites: z.array(InviteSchema),
});

/** Creation response: the only time the token and URL are available. */
export const CreatedInviteSchema = InviteSchema.extend({
  token: z.string(),
  url: z.string(),
});
export type CreatedInvite = z.infer<typeof CreatedInviteSchema>;

export const InvitePreviewSchema = z.looseObject({
  workspace_id: z.string(),
  workspace_name: z.string(),
  role: GroupMappingRoleSchema,
  expires_at: z.string(),
  invited_email: z.string().nullable(),
});
export type InvitePreview = z.infer<typeof InvitePreviewSchema>;

export const InviteAcceptSchema = z.looseObject({
  workspace_id: z.string(),
  role: GroupMappingRoleSchema,
});

// ── Flows ────────────────────────────────────────────────

export const FlowSummarySchema = z.looseObject({
  id: z.string().min(1),
  name: z.string(),
  description: z.string(),
  /** Derived from the last execution when the flow has run, else the stored status. */
  status: z.string(),
  /** ISO timestamp of the last execution, or null if it has never run. */
  last_run_at: z.string().nullable(),
  nodes: z.number(),
  edges: z.number(),
  created_at: z.string(),
  updated_at: z.string(),
  revision: z.number().int().min(1),
  updated_by: z.uuid().nullable(),
});
export type FlowSummary = z.infer<typeof FlowSummarySchema>;

export const FlowListResponseSchema = z.looseObject({
  flows: z.array(FlowSummarySchema),
  total: z.number(),
});
export type FlowListResponse = z.infer<typeof FlowListResponseSchema>;

/** The flow the editor loads. The canvas maps over `canvas_nodes` and
 *  `canvas_edges`, so they must be arrays when present. */
export const FlowDetailSchema = z.looseObject({
  id: z.string().min(1),
  name: z.string(),
  description: z.string(),
  version: z.string(),
  status: z.string(),
  /** True while the flow's public hooks are live (deployed snapshot exists). */
  deployed: z.boolean().optional(),
  nodes: z.array(z.unknown()),
  edges: z.array(z.unknown()),
  canvas_nodes: z.array(z.unknown()).nullish(),
  canvas_edges: z.array(z.unknown()).nullish(),
  viewport: z.object({ x: z.number(), y: z.number(), zoom: z.number() }),
  config: z.unknown(),
  created_at: z.string(),
  updated_at: z.string(),
  revision: z.number().int().min(1),
  updated_by: z.uuid().nullable(),
});
export type FlowDetail = z.infer<typeof FlowDetailSchema>;

export const FlowConflictSchema = z.looseObject({
  error: z.string(),
  current_revision: z.number().int().min(1),
  updated_by: z.uuid().nullable(),
});
export type FlowConflict = z.infer<typeof FlowConflictSchema>;

/** Create/import response: the app navigates to its id. */
export const CreateFlowResponseSchema = z.looseObject({
  id: z.string().min(1),
  name: z.string(),
  description: z.string().optional(),
  status: z.string().optional(),
  created_at: z.string().optional(),
});
export type CreateFlowResponse = z.infer<typeof CreateFlowResponseSchema>;

/** Start/deploy response. `node_map` links engine events (by core node id)
 *  to canvas nodes. */
export const StartFlowResponseSchema = z
  .looseObject({
    flow_id: z.string(),
    trace_id: z.string().optional(),
    status: z.enum(["deployed", "scheduled", "queued"]),
    node_map: z.record(z.string(), z.string()),
    routes: z
      .array(z.object({ method: z.string(), path: z.string() }))
      .optional(),
    deployment_revision_id: z.uuid().optional(),
  })
  .superRefine((response, context) => {
    if (response.status === "queued" && !response.trace_id) {
      context.addIssue({
        code: "custom",
        path: ["trace_id"],
        message: "Queued flow starts require a trace ID",
      });
    }
  });
export type StartFlowResponse = z.infer<typeof StartFlowResponseSchema>;

// ── Engine events (WebSocket) ────────────────────────────

/** An engine event. Unknown event types are kept (the log shows them
 *  generically); known fields must have the right type. */
export const EngineEventSchema = z.looseObject({
  type: z.string().min(1),
  flow_id: z.string().optional(),
  trace_id: z.string().optional(),
  node_id: z.string().optional(),
  from_node: z.string().optional(),
  to_node: z.string().optional(),
  message_id: z.string().optional(),
  duration_us: z.number().optional(),
  duration_ms: z.number().optional(),
  error: z.string().optional(),
  /** Payload preview for message_sent events */
  payload: z.unknown().optional(),
  /** Output preview for node_completed events */
  output: z.unknown().optional(),
  /** Streaming chunk for stream_chunk events */
  chunk: z.string().optional(),
  /** Whether streaming is complete for stream_chunk events */
  done: z.boolean().optional(),
});
export type EngineEvent = z.infer<typeof EngineEventSchema>;

export const FlowPresenceUserSchema = z.looseObject({
  user_id: z.uuid(),
  username: z.string(),
});
export type FlowPresenceUser = z.infer<typeof FlowPresenceUserSchema>;

export const FlowPresenceEventSchema = z.looseObject({
  type: z.literal("flow_presence"),
  flow_id: z.uuid(),
  users: z.array(FlowPresenceUserSchema),
});
export type FlowPresenceEvent = z.infer<typeof FlowPresenceEventSchema>;

// ── Plugins ──────────────────────────────────────────────

const PORT_TYPES = [
  "any",
  "string",
  "number",
  "boolean",
  "object",
  "array",
  "binary",
] as const;

export const PluginPortSchema = z.looseObject({
  id: z.string(),
  name: z.string(),
  // Types the editor doesn't know are shown as `any`.
  type: z.enum(PORT_TYPES).catch("any"),
  required: z.boolean().default(false),
});

/** One entry of GET /plugins, shaped like an editor node definition. */
export const PluginEntrySchema = z.looseObject({
  type: z.string().min(1),
  label: z.string().optional(),
  description: z.string().optional(),
  icon: z.string().optional(),
  inputs: z.array(PluginPortSchema).default([]),
  outputs: z.array(PluginPortSchema).default([]),
  defaultConfig: z.record(z.string(), z.unknown()).default({}),
});
export type PluginEntry = z.infer<typeof PluginEntrySchema>;

export const PluginListSchema = z.looseObject({
  plugins: z.array(z.unknown()),
});

export const McpToolSchema = z.looseObject({
  name: z.string().min(1),
  description: z.string().optional(),
  inputSchema: z.record(z.string(), z.unknown()),
});
export type McpTool = z.infer<typeof McpToolSchema>;

export const McpToolsResponseSchema = z.looseObject({
  tools: z.array(McpToolSchema),
});

export const OpenApiSpecSummarySchema = z.looseObject({
  id: z.string().min(1),
  name: z.string(),
  title: z.string().optional(),
  specVersion: z.string().optional(),
  createdAt: z.string().optional(),
  operationCount: z.number().optional(),
});
export type OpenApiSpecSummary = z.infer<typeof OpenApiSpecSummarySchema>;

export const OpenApiSpecListSchema = z.looseObject({
  specs: z.array(OpenApiSpecSummarySchema),
});

export const OpenApiOperationSchema = z.looseObject({
  operationId: z.string().min(1),
  method: z.string().min(1),
  path: z.string().min(1),
  summary: z.string().nullish(),
  parameters: z
    .array(
      z.looseObject({
        name: z.string(),
        location: z.string(),
        required: z.boolean().default(false),
        schema: z.unknown().optional(),
      }),
    )
    .default([]),
  requestBody: z.unknown().nullish(),
  securitySchemes: z.array(z.string()).default([]),
});
export type OpenApiOperation = z.infer<typeof OpenApiOperationSchema>;

export const OpenApiOperationsResponseSchema = z.looseObject({
  servers: z.array(z.string()).default([]),
  operations: z.array(OpenApiOperationSchema),
});
export type OpenApiOperationsResponse = z.infer<
  typeof OpenApiOperationsResponseSchema
>;
