import { api } from "@/api/client";
import {
  type OpenApiOperationsResponse,
  OpenApiOperationsResponseSchema,
  OpenApiSpecListSchema,
  type OpenApiSpecSummary,
  OpenApiSpecSummarySchema,
} from "@/lib/schemas";

export type {
  OpenApiOperation,
  OpenApiOperationsResponse,
  OpenApiSpecSummary,
} from "@/lib/schemas";

export const openApiApi = {
  list: (): Promise<OpenApiSpecSummary[]> =>
    api
      .get("openapi-specs")
      .json<unknown>()
      .then((r) => OpenApiSpecListSchema.parse(r).specs),

  operations: (id: string): Promise<OpenApiOperationsResponse> =>
    api
      .get(`openapi-specs/${encodeURIComponent(id)}/operations`)
      .json<unknown>()
      .then((r) => OpenApiOperationsResponseSchema.parse(r)),

  create: (
    name: string,
    spec: Record<string, unknown>,
  ): Promise<OpenApiSpecSummary> =>
    api
      .post("openapi-specs", { json: { name, spec }, retry: 0 })
      .json<unknown>()
      .then((r) => OpenApiSpecSummarySchema.parse(r)),

  remove: (id: string): Promise<void> =>
    api
      .delete(`openapi-specs/${encodeURIComponent(id)}`, { retry: 0 })
      .then(() => undefined),
};
