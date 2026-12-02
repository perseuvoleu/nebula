// Authenticated fetch against the same-origin gateway. The bearer token persists in
// localStorage (never in URLs); a 401 or explicit logout clears it and notifies the app.

const TOKEN_KEY = "nebula-token";
let token: string = safeRead();
const listeners = new Set<() => void>();

function safeRead(): string {
  try {
    const persisted = localStorage.getItem(TOKEN_KEY);
    if (persisted) return persisted;
    const legacy = sessionStorage.getItem(TOKEN_KEY);
    if (legacy) {
      localStorage.setItem(TOKEN_KEY, legacy);
      return legacy;
    }
    return "";
  } catch {
    return "";
  }
}

const cleared = new Set<() => void>();
let generation = 0;

/** Changes whenever the signed-in session ends; work started under an older value must not write anything. */
export const authGeneration = (): number => generation;

/** Runs on logout and on a rejected token, for state that must not outlive the signed-in session. */
export function onTokenCleared(fn: () => void): void {
  cleared.add(fn);
}

export function getToken(): string {
  return token;
}

export function setToken(value: string): void {
  token = value;
  try {
    if (value) {
      localStorage.setItem(TOKEN_KEY, value);
      sessionStorage.setItem(TOKEN_KEY, value);
    } else {
      localStorage.removeItem(TOKEN_KEY);
      sessionStorage.removeItem(TOKEN_KEY);
    }
  } catch {
    // Storage unavailable: keep the token in memory for this page only.
  }
  if (!value) {
    generation += 1;
    cleared.forEach((fn) => fn());
  }
  listeners.forEach((fn) => fn());
}

export function onAuthChange(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

export class ApiError extends Error {
  status: number;
  /** True when the request may have reached the gateway (timeout/network after send). */
  uncertain: boolean;
  data: Record<string, unknown>;
  constructor(message: string, status: number, uncertain = false, data: Record<string, unknown> = {}) {
    super(message);
    this.status = status;
    this.uncertain = uncertain;
    this.data = data;
  }
}

/** User-facing text for any failure; unknown errors get one generic label. */
export function describeError(error: unknown): string {
  return error instanceof ApiError ? error.message : "Eroare neașteptată";
}

/** The request may have been executed although no acknowledgement arrived. */
export function isUncertain(error: unknown): boolean {
  return error instanceof ApiError && (error.uncertain || error.status === 504);
}

export interface RequestOptions {
  signal?: AbortSignal;
  timeoutMs?: number;
  /** Validate login credentials without publishing authenticated application state. */
  token?: string;
}

export async function api<T>(
  path: string,
  query: Record<string, string | undefined> = {},
  body?: unknown,
  options: RequestOptions = {},
): Promise<T> {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query)) if (value !== undefined) params.set(key, value);
  const url = `/api/${path}${params.size ? `?${params}` : ""}`;
  const timeout = AbortSignal.timeout(options.timeoutMs ?? 30000);
  const signal = options.signal ? AbortSignal.any([options.signal, timeout]) : timeout;
  const requestToken = options.token ?? token;
  let response: Response;
  try {
    response = await fetch(url, {
      method: body === undefined ? "GET" : "POST",
      cache: "no-store",
      redirect: "manual",
      headers: {
        Authorization: `Bearer ${requestToken}`,
        ...(body === undefined ? {} : { "Content-Type": "application/json" }),
      },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      signal,
    });
  } catch {
    if (options.signal?.aborted) throw new ApiError("Anulat", 0);
    // A mutation is "uncertain" only when it could have reached the gateway: online, and either
    // timed out or dropped mid-flight. A request made while offline never left the phone.
    const message = timeout.aborted ? "Serverul nu a răspuns la timp" : "Fără conexiune la server";
    throw new ApiError(message, 0, body !== undefined && navigator.onLine);
  }
  if (response.type === "opaqueredirect" || (response.status >= 300 && response.status < 400)) {
    if (typeof window !== "undefined") {
      try {
        const last = Number(sessionStorage.getItem("nebula_cf_reauth_at") || "0");
        if (Date.now() - last > 10_000) {
          sessionStorage.setItem("nebula_cf_reauth_at", String(Date.now()));
          window.location.reload();
        }
      } catch { /* ignore storage errors */ }
    }
    throw new ApiError("Sesiunea de autentificare a expirat. Reîncarcă pagina.", 401);
  }
  let data: { error?: string } & Record<string, unknown> = {};
  try {
    data = await response.json();
  } catch {
    if (response.ok) throw new ApiError("Răspuns invalid de la server", response.status);
  }
  if (response.status === 401) {
    // A failed login must stay mounted to show its error. A stale request must
    // also not clear credentials accepted by a newer login.
    if (options.token === undefined && requestToken === token) setToken("");
    throw new ApiError("Token respins. Autentifică-te din nou.", 401);
  }
  if (!response.ok) throw new ApiError(typeof data.error === "string" ? data.error : "Cererea a eșuat", response.status, false, data);
  return data as T;
}

export function attemptId(): string {
  const bytes = new Uint8Array(12);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}
