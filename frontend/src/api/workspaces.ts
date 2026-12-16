import { api } from "@/api/client";
import {
  type GroupMapping,
  GroupMappingListSchema,
  type GroupMappingRole,
  GroupMappingSchema,
} from "@/lib/schemas";

export type { GroupMapping, GroupMappingRole } from "@/lib/schemas";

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
};
