import { api } from "@/api/client";
import {
  type CreatedInvite,
  CreatedInviteSchema,
  type GroupMapping,
  GroupMappingListSchema,
  type GroupMappingRole,
  GroupMappingSchema,
  type Invite,
  InviteAcceptSchema,
  InviteListSchema,
  type InvitePreview,
  InvitePreviewSchema,
  type WorkspaceMember,
  WorkspaceMemberListSchema,
} from "@/lib/schemas";

export type {
  CreatedInvite,
  GroupMapping,
  GroupMappingRole,
  Invite,
  InvitePreview,
  WorkspaceMember,
} from "@/lib/schemas";

export interface CreateInviteInput {
  role: GroupMappingRole;
  email?: string;
  expires_in_hours: number;
  /** `null` means unlimited (only valid without an email). */
  max_uses: number | null;
}

export const workspacesApi = {
  listGroupMappings: (workspaceId: string): Promise<GroupMapping[]> =>
    api
      .get(`workspaces/${workspaceId}/group-mappings`)
      .json<unknown>()
      .then((v) => GroupMappingListSchema.parse(v).mappings),

  createGroupMapping: (
    workspaceId: string,
    oidcGroup: string,
    role: GroupMappingRole,
  ): Promise<GroupMapping> =>
    api
      .post(`workspaces/${workspaceId}/group-mappings`, {
        json: { oidc_group: oidcGroup, role },
      })
      .json<unknown>()
      .then((v) => GroupMappingSchema.parse(v)),

  deleteGroupMapping: (workspaceId: string, mappingId: string) =>
    api
      .delete(`workspaces/${workspaceId}/group-mappings/${mappingId}`)
      .json<unknown>(),

  listMembers: (workspaceId: string): Promise<WorkspaceMember[]> =>
    api
      .get(`workspaces/${workspaceId}/members`)
      .json<unknown>()
      .then((v) => WorkspaceMemberListSchema.parse(v).members),

  addMember: (workspaceId: string, email: string, role: GroupMappingRole) =>
    api
      .post(`workspaces/${workspaceId}/members`, { json: { email, role } })
      .json<unknown>(),

  removeMember: (workspaceId: string, userId: string) =>
    api.delete(`workspaces/${workspaceId}/members/${userId}`).json<unknown>(),

  listInvites: (workspaceId: string): Promise<Invite[]> =>
    api
      .get(`workspaces/${workspaceId}/invites`)
      .json<unknown>()
      .then((v) => InviteListSchema.parse(v).invites),

  createInvite: (
    workspaceId: string,
    input: CreateInviteInput,
  ): Promise<CreatedInvite> =>
    api
      .post(`workspaces/${workspaceId}/invites`, { json: input })
      .json<unknown>()
      .then((v) => CreatedInviteSchema.parse(v)),

  revokeInvite: (workspaceId: string, inviteId: string) =>
    api.delete(`workspaces/${workspaceId}/invites/${inviteId}`).json<unknown>(),

  previewInvite: (token: string): Promise<InvitePreview> =>
    api
      .get(`invites/${encodeURIComponent(token)}`)
      .json<unknown>()
      .then((v) => InvitePreviewSchema.parse(v)),

  acceptInvite: (token: string) =>
    api
      .post(`invites/${encodeURIComponent(token)}/accept`)
      .json<unknown>()
      .then((v) => InviteAcceptSchema.parse(v)),
};
