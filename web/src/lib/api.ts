import { authenticatedFetch, authenticationExpired } from "./authentication";

export class ApiError extends Error {
  constructor(
    public status: number,
    public code: string,
    message: string,
    public retryAfterSeconds?: number,
  ) {
    super(message);
  }
}

export interface Resource<T> {
  data: T;
  etag: string | null;
  /** Fleet input values retain their original JSON number tokens for editing. */
  rawJson?: string;
}

export async function api<T>(path: string, options: RequestInit = {}): Promise<Resource<T>> {
  const headers = new Headers(options.headers);
  headers.set("accept", "application/json");
  if (options.body && typeof options.body === "string")
    headers.set("content-type", "application/json");
  const response = await authenticatedFetch(`/api/v1${path}`, {
    ...options,
    headers,
  });
  const contentType = response.headers.get("content-type") || "";
  if (
    !contentType.includes("application/json") &&
    !contentType.includes("application/problem+json")
  ) {
    throw new ApiError(
      response.status,
      "InvalidResponse",
      "The server did not return a valid API response.",
    );
  }
  const rawJson = await response.text();
  const data = JSON.parse(rawJson);
  if (authenticationExpired())
    throw new ApiError(401, "AuthenticationRequired", "Authentication required.");
  if (!response.ok)
    throw new ApiError(
      response.status,
      data.code || "RequestFailed",
      data.detail || `Request failed (${response.status}).`,
      retryDelay(response.headers.get("retry-after")),
    );
  // Compression proxies can weaken ETag without changing the desired revision.
  // The origin supplies its opaque write version separately from that validator.
  const version = response.headers.get("shaula-resource-version") ?? response.headers.get("etag");
  return {
    data,
    etag: version && /^"[\x21\x23-\x7e]+"$/.test(version) ? version : null,
    ...((!options.method || options.method === "GET") && /^\/fleets\/[^/]+$/.test(path)
      ? { rawJson }
      : {}),
  };
}

export const resourcePath = (kind: string, key: string) => `/${kind}/${encodeURIComponent(key)}`;

/** Follows the opaque `next_cursor` of a paginated registry list and merges `field`. */
export async function apiAllPages<K extends string, T>(
  path: string,
  field: K,
  options: RequestInit = {},
): Promise<Resource<Record<K, T[]>>> {
  const items: T[] = [];
  const seen = new Set<string>();
  const sep = path.includes("?") ? "&" : "?";
  let url = `${path}${sep}limit=200`;
  for (let page = 0; page < 1_000; page += 1) {
    const { data } = await api<Record<K, T[]> & { next_cursor?: string | null }>(url, options);
    if (!Array.isArray(data[field]))
      throw new ApiError(502, "InvalidResponse", "The server did not return a valid list.");
    items.push(...data[field]);
    const next = data.next_cursor;
    if (!next) return { data: { [field]: items } as Record<K, T[]>, etag: null };
    if (seen.has(next))
      throw new ApiError(502, "InvalidResponse", "The server repeated a list cursor.");
    seen.add(next);
    url = `${path}${sep}limit=200&cursor=${encodeURIComponent(next)}`;
  }
  throw new ApiError(502, "InvalidResponse", "The list has too many pages.");
}

// Keep the key for an unchanged request so retrying an uncertain write is safe.
export class MutationAttempt {
  private fingerprint = "";
  private key = "";
  headers(
    method: string,
    path: string,
    body: string | undefined,
    etag: string | null,
    create: boolean,
  ) {
    const fingerprint = JSON.stringify([method, path, body, etag, create]);
    if (fingerprint !== this.fingerprint) {
      this.fingerprint = fingerprint;
      this.key = crypto.randomUUID();
    }
    if (!create && !etag)
      throw new Error("The resource version is missing. Refresh before making changes.");
    return {
      "idempotency-key": this.key,
      ...(create ? { "if-none-match": "*" } : { "if-match": etag! }),
    };
  }
}

export function errorMessage(error: unknown): string {
  if (error instanceof ApiError) {
    if (error.status === 401)
      return "Authentication required. Your session is missing or has expired.";
    if (error.status === 403) return "You do not have permission for this operation.";
    if (error.status === 412)
      return "This resource changed since you opened it. Reopen it to review the latest version before trying again.";
  }
  return error instanceof Error ? error.message : "The request could not be completed.";
}

function retryDelay(value: string | null): number | undefined {
  if (!value) return undefined;
  const seconds = /^\d+$/.test(value) ? Number(value) : (Date.parse(value) - Date.now()) / 1000;
  return Number.isFinite(seconds) ? Math.max(0, seconds) : undefined;
}
