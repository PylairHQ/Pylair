/** `pylair diagnostics` - local-only reading of support bundles and log
 * directories, plus the filesystem locations a project writes to. Nothing in
 * this module opens a socket: bundles are evidence, not telemetry. */

import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { basename, isAbsolute, join, resolve } from "node:path";
import { loadTauriConfig } from "./config.js";
import { paint, truncate, ui } from "./ui/index.js";

type JsonObject = Record<string, unknown>;

interface RawRow {
  event: JsonObject;
  ordinal: number;
  file?: string;
}

interface NormalizedRow {
  event: JsonObject;
  time: number;
  seq: number;
  ordinal: number;
}

export interface DiagnosticsShowOptions {
  input: string;
  kinds: string[];
  sources: string[];
  generations: number[];
  since?: number;
  tail?: number;
  json: boolean;
}

export interface TornRead {
  events: JsonObject[];
  skipped: number;
}

const CORE_KEYS = new Set([
  "v",
  "at",
  "seq",
  "source",
  "kind",
  "generation",
  "attribution",
  "call_id",
  "line",
  "shard",
]);

function object(v: unknown): v is JsonObject {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function numberOrNull(v: unknown): number | null {
  return typeof v === "number" && Number.isFinite(v) ? v : null;
}

function stringOrNull(v: unknown): string | null {
  return typeof v === "string" ? v : null;
}

/** The TypeScript mirror of the host's lossy JSONL reader. Only complete,
 * newline-terminated object rows count; malformed rows and a torn final row
 * are skipped and counted rather than making the whole file unreadable. */
export function readJsonlLossy(bytes: Buffer): TornRead {
  const events: JsonObject[] = [];
  let skipped = 0;
  let start = 0;
  while (start < bytes.length) {
    const nl = bytes.indexOf(0x0a, start);
    const complete = nl !== -1;
    const end = complete ? nl : bytes.length;
    const raw = bytes.subarray(start, end);
    if (!complete && raw.length > 0) skipped++;
    if (complete && raw.length > 0) {
      try {
        const parsed: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(raw));
        if (object(parsed)) events.push(parsed);
        else skipped++;
      } catch {
        skipped++;
      }
    }
    if (!complete) break;
    start = nl + 1;
  }
  return { events, skipped };
}

function rotatedShardNumber(name: string): number | null {
  const m = /^events\.(\d+)\.jsonl$/.exec(name);
  return m ? Number(m[1]) : null;
}

/** The shard order the host export uses: higher-numbered rotated shards are
 * older, then the current shard, then imported watchdog rows. Sorting by the
 * row timestamps below is authoritative; this order only stabilizes ties. */
export function directoryShardFiles(dir: string): string[] {
  const names = readdirSync(dir);
  const rotated = names
    .map((name) => ({ name, n: rotatedShardNumber(name) }))
    .filter((x): x is { name: string; n: number } => x.n !== null)
    .sort((a, b) => b.n - a.n)
    .map((x) => x.name);
  return [
    ...rotated,
    ...(names.includes("events.jsonl") ? ["events.jsonl"] : []),
    ...(names.includes("upwatch.jsonl") ? ["upwatch.jsonl"] : []),
  ].map((name) => join(dir, name));
}

function rowsFromFile(file: string, firstOrdinal: number): { rows: RawRow[]; skipped: number } {
  const read = readJsonlLossy(readFileSync(file));
  const shard = basename(file);
  return {
    rows: read.events.map((event, i) => ({ event, ordinal: firstOrdinal + i, file: shard })),
    skipped: read.skipped,
  };
}

function normalizeRows(rows: RawRow[]): NormalizedRow[] {
  return rows.map(({ event, ordinal, file }) => {
    const normalized: JsonObject = { ...event };
    normalized.v = numberOrNull(event.v);
    normalized.at = stringOrNull(event.at);
    normalized.seq = numberOrNull(event.seq);
    normalized.source = stringOrNull(event.source) ?? "unknown";
    normalized.kind = stringOrNull(event.kind) ?? "unknown";
    normalized.generation = numberOrNull(event.generation);
    normalized.attribution = stringOrNull(event.attribution);
    normalized.call_id = numberOrNull(event.call_id);
    normalized.line = stringOrNull(event.line);
    normalized.shard = stringOrNull(event.shard) ?? file ?? null;
    const at = normalized.at as string | null;
    const parsed = at ? Date.parse(at) : Number.NaN;
    return {
      event: normalized,
      time: Number.isFinite(parsed) ? parsed : Number.POSITIVE_INFINITY,
      seq: numberOrNull(normalized.seq) ?? Number.POSITIVE_INFINITY,
      ordinal,
    };
  });
}

function compareRows(a: NormalizedRow, b: NormalizedRow): number {
  if (a.time !== b.time) return a.time - b.time;
  if (a.seq !== b.seq) return a.seq - b.seq;
  const as = String(a.event.source);
  const bs = String(b.event.source);
  if (as !== bs) return as.localeCompare(bs);
  return a.ordinal - b.ordinal;
}

function loadInput(inputPath: string): { rows: NormalizedRow[]; skipped: number; header: JsonObject | null; kind: "bundle" | "directory" } {
  const input = resolve(inputPath);
  if (!existsSync(input)) throw new Error(`${inputPath} does not exist`);
  if (statSync(input).isDirectory()) {
    const files = directoryShardFiles(input);
    if (files.length === 0)
      throw new Error(`${inputPath} has no events.jsonl, rotated events shards, or upwatch.jsonl`);
    const rows: RawRow[] = [];
    let skipped = 0;
    let ordinal = 0;
    for (const file of files) {
      const part = rowsFromFile(file, ordinal);
      rows.push(...part.rows);
      ordinal += part.rows.length;
      skipped += part.skipped;
    }
    return {
      rows: normalizeRows(rows).sort(compareRows),
      skipped,
      header: null,
      kind: "directory",
    };
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(readFileSync(input, "utf8"));
  } catch (e) {
    throw new Error(`${inputPath} is not readable JSON: ${(e as Error).message}`);
  }
  if (!object(parsed)) throw new Error(`${inputPath} is not a support bundle object`);
  if (parsed.schema !== 1) {
    const schema = typeof parsed.schema === "number" ? `schema ${parsed.schema}` : "an unknown schema";
    throw new Error(`${inputPath} uses ${schema}; this CLI reads support bundle schema 1`);
  }
  if (!Array.isArray(parsed.events)) throw new Error(`${inputPath} is a schema 1 bundle without an events array`);
  let skipped = 0;
  const rows: RawRow[] = [];
  parsed.events.forEach((event, ordinal) => {
    if (object(event)) rows.push({ event, ordinal });
    else skipped++;
  });
  return {
    rows: normalizeRows(rows).sort(compareRows),
    skipped,
    header: parsed,
    kind: "bundle",
  };
}

function rowTime(row: NormalizedRow): number | null {
  return row.time === Number.POSITIVE_INFINITY ? null : row.time;
}

function applyFilters(rows: NormalizedRow[], opts: DiagnosticsShowOptions): NormalizedRow[] {
  let out = rows;
  if (opts.kinds.length) out = out.filter((r) => opts.kinds.includes(String(r.event.kind)));
  if (opts.sources.length) out = out.filter((r) => opts.sources.includes(String(r.event.source)));
  if (opts.generations.length)
    out = out.filter((r) => {
      const generation = numberOrNull(r.event.generation);
      return generation !== null && opts.generations.includes(generation);
    });
  if (opts.since !== undefined) out = out.filter((r) => rowTime(r) !== null && rowTime(r)! >= opts.since!);
  out = dedupeFatalMirrors(out);
  if (opts.tail !== undefined) out = opts.tail === 0 ? [] : out.slice(-opts.tail);
  return out;
}

/** Collapse the one duplicate the host itself suppresses when it sees both
 * copies live: an exact stderr line in one generation where the attributed
 * frame copy is within 250ms of the fd copy. This is display normalization,
 * never a claim of causation for any other pair. */
function dedupeFatalMirrors(rows: NormalizedRow[]): NormalizedRow[] {
  const attributed = rows.filter(
    (r) => r.event.kind === "stderr" && r.event.attribution === "certain" && typeof r.event.line === "string",
  );
  const drop = new Set<NormalizedRow>();
  const consumed = new Set<NormalizedRow>();
  for (const row of rows) {
    if (row.event.kind !== "stderr" || row.event.attribution === "certain") continue;
    if (typeof row.event.line !== "string" || row.event.generation === null) continue;
    const time = rowTime(row);
    if (time === null) continue;
    const match = attributed.find(
      (a) =>
        !consumed.has(a) &&
        a.event.generation === row.event.generation &&
        a.event.line === row.event.line &&
        rowTime(a) !== null &&
        Math.abs(rowTime(a)! - time) <= 250,
    );
    if (match) {
      consumed.add(match);
      drop.add(row);
    }
  }
  return rows.filter((r) => !drop.has(r));
}

function healthSummary(health: unknown): string | null {
  if (!object(health)) return null;
  const bits = [
    typeof health.state === "string" ? `state=${health.state}` : null,
    typeof health.generation === "number" ? `generation=${health.generation}` : null,
  ];
  if (object(health.liveness)) {
    if (typeof health.liveness.transport === "string") bits.push(`transport=${health.liveness.transport}`);
    if (typeof health.liveness.loop === "string") bits.push(`loop=${health.liveness.loop}`);
  }
  if (object(health.restarts) && typeof health.restarts.crashes_in_window === "number")
    bits.push(`crashes=${health.restarts.crashes_in_window}`);
  return bits.length ? bits.join(" ") : JSON.stringify(health);
}

function printHeader(input: string, kind: "bundle" | "directory", header: JsonObject | null): void {
  if (!header) {
    ui.header("pylair diagnostics", [["input", `${input} (diagnostics directory)`]], [`input: ${input} (diagnostics directory)`]);
    return;
  }
  const app = object(header.app) ? header.app : {};
  const pylair = object(header.pylair) ? header.pylair : {};
  const os = object(header.os) ? header.os : {};
  const redaction = object(header.redaction) ? header.redaction : {};
  const pairs: [string, string][] = [
    ["input", input],
    [
      "app",
      [app.name, app.version, app.identifier ? `(${app.identifier})` : null].filter(Boolean).join(" ") || "unknown",
    ],
    [
      "pylair",
      `npm=${pylair.npm ?? "unknown"} crate=${pylair.crate ?? "unknown"} python=${pylair.python ?? "unknown"}`,
    ],
    ["os", [os.os, os.arch, os.version].filter(Boolean).join(" ") || "unknown"],
    ["created", String(header.created_at ?? "unknown")],
    ["redaction", `stderr=${redaction.stderr ?? "unknown"} rules=${redaction.rules ?? redaction.rules_version ?? "unknown"}`],
  ];
  const health = healthSummary(header.health);
  if (health) pairs.push(["health", health]);
  else if (header.health === null) pairs.push(["health", "null (offline export)"]);
  ui.header("pylair support bundle", pairs, pairs.map(([k, v]) => `${k}: ${v}`));
}

function detailFor(event: JsonObject): string {
  if (typeof event.line === "string" && event.line.length) return event.line;
  const extras: JsonObject = {};
  for (const [k, v] of Object.entries(event)) {
    if (!CORE_KEYS.has(k) && v !== null) extras[k] = v;
  }
  if (typeof extras.event === "string") {
    const { event: name, ...rest } = extras;
    const restText = Object.keys(rest).length ? ` ${JSON.stringify(rest)}` : "";
    return `${name}${restText}`;
  }
  return Object.keys(extras).length ? JSON.stringify(extras) : "";
}

function printTimeline(rows: NormalizedRow[]): void {
  const width = ui.caps.columns;
  for (const row of rows) {
    const e = row.event;
    const at = typeof e.at === "string" ? e.at : "no timestamp";
    const source = String(e.source).padEnd(7);
    const kindCol = String(e.kind).padEnd(12);
    const generation = e.generation === null ? "gen-" : `gen${e.generation}`;
    const seq = e.seq === null ? "seq-" : `seq${e.seq}`;
    const attribution =
      typeof e.attribution === "string"
        ? ` ${e.attribution === "certain" ? paint(ui.caps, "ok", "certain") : paint(ui.caps, "warn", e.attribution)}`
        : "";
    const call = typeof e.call_id === "number" ? ` call=${e.call_id}` : "";
    const shard = typeof e.shard === "string" ? ` [${e.shard}]` : "";
    const plainWidth = `${at}  ${source} ${kindCol} ${generation} ${seq}${e.attribution ? ` ${e.attribution}` : ""}${call}${shard}  `.length;
    const oneLine = detailFor(e).replace(/\s+/g, " ");
    const detail = ui.caps.fancy
      ? truncate(oneLine, Math.max(12, width - 2 - plainWidth), ui.sym.ellipsis)
      : oneLine;
    const sourcePainted = paint(
      ui.caps,
      e.source === "runtime" ? "accent" : e.source === "upwatch" ? "warn" : "muted",
      source,
    );
    const kindPainted = paint(ui.caps, e.kind === "stderr" ? "warn" : "bold", kindCol);
    const prefix = `${paint(ui.caps, "muted", at)}  ${sourcePainted} ${kindPainted} ${paint(ui.caps, "muted", `${generation} ${seq}`)}${attribution}${paint(ui.caps, "muted", call + shard)}  `;
    ui.line(`${prefix}${detail}`);
  }
}

export function parseDiagnosticsShowArgs(rest: string[]): DiagnosticsShowOptions {
  const out: DiagnosticsShowOptions = { input: "", kinds: [], sources: [], generations: [], json: false };
  for (let i = 0; i < rest.length; i++) {
    const arg = rest[i];
    const eq = arg.indexOf("=");
    const key = arg.startsWith("--") && eq !== -1 ? arg.slice(0, eq) : arg;
    const inline = arg.startsWith("--") && eq !== -1 ? arg.slice(eq + 1) : undefined;
    const value = (name: string): string => {
      const v = inline ?? rest[++i];
      if (v === undefined) throw new Error(`${name} needs a value`);
      return v;
    };
    const list = (into: string[], name: string) => {
      for (const part of value(name).split(",")) if (part) into.push(part);
    };
    if (key === "--kind") list(out.kinds, "--kind");
    else if (key === "--source") list(out.sources, "--source");
    else if (key === "--generation") {
      const n = Number(value("--generation"));
      if (!Number.isInteger(n) || n < 0) throw new Error("--generation must be a non-negative integer");
      out.generations.push(n);
    } else if (key === "--since") {
      const text = value("--since");
      const time = Date.parse(text);
      if (!Number.isFinite(time)) throw new Error(`--since must be an ISO date or timestamp, got '${text}'`);
      out.since = time;
    } else if (key === "--tail") {
      const n = Number(value("--tail"));
      if (!Number.isInteger(n) || n < 0) throw new Error("--tail must be a non-negative integer");
      out.tail = n;
    } else if (key === "--stderr") out.kinds.push("stderr");
    else if (key === "--json") out.json = true;
    else if (arg.startsWith("-")) throw new Error(`unknown option '${arg}'`);
    else if (!out.input) out.input = arg;
    else throw new Error(`unexpected argument '${arg}'`);
  }
  if (!out.input) throw new Error("usage: pylair diagnostics show <bundle.json|diagnostics-dir> [options]");
  return out;
}

/** Render or machine-print a bundle or directory. Returns the process exit code. */
export function diagnosticsShow(opts: DiagnosticsShowOptions): number {
  const loaded = loadInput(opts.input);
  const rows = applyFilters(loaded.rows, opts);
  if (opts.json) {
    process.stdout.write(
      JSON.stringify(
        {
          events: rows.map((r) => r.event),
          skipped_torn_lines: loaded.skipped,
        },
        null,
        2,
      ) + "\n",
    );
    return 0;
  }
  printHeader(opts.input, loaded.kind, loaded.header);
  if (rows.length === 0) ui.note("no matching events");
  else printTimeline(rows);
  ui.line();
  ui.note(`torn/malformed lines skipped: ${loaded.skipped}`);
  return 0;
}


export function parseDiagnosticsPathArgs(rest: string[]): { dir?: string } {
  let dir: string | undefined;
  for (let i = 0; i < rest.length; i++) {
    const arg = rest[i];
    if (arg === "--dir") {
      dir = rest[++i];
      if (dir === undefined) throw new Error("--dir needs a value");
    } else if (arg.startsWith("--dir=")) dir = arg.slice("--dir=".length);
    else if (arg.startsWith("-")) throw new Error(`unknown option '${arg}'`);
    else throw new Error(`unexpected argument '${arg}'`);
  }
  return { dir };
}

export interface DiagnosticsLocations {
  identifier: string;
  dev: string;
  installed: string;
  override: string | null;
}

function installedDataRoot(platform: NodeJS.Platform, env: NodeJS.ProcessEnv, home: string): string {
  if (platform === "win32") return env.APPDATA ?? join(home, "AppData", "Roaming");
  if (platform === "darwin") return join(home, "Library", "Application Support");
  return env.XDG_DATA_HOME ?? join(home, ".local", "share");
}


function configuredAppDataOverride(raw: unknown, dataRoot: string, home: string): string | null {
  let value: string | null = null;
  if (typeof raw === "string") value = raw;
  else if (object(raw) && typeof raw.data === "string") value = raw.data;
  if (!value) return null;
  if (value.startsWith("$DATA")) {
    const rest = value.slice("$DATA".length).replace(/^[\\/]+/, "");
    return join(dataRoot, rest);
  }
  if (value.startsWith("$HOME")) {
    const rest = value.slice("$HOME".length).replace(/^[\\/]+/, "");
    return join(home, rest);
  }
  if (isAbsolute(value)) return value;
  return join("<install-dir>", value);
}

/** Resolve the same per-OS roots Tauri uses by default. In dev, debug builds
 * honor PYLAIR_APP_DATA_DIR; without that override they use the installed
 * location. This is a calculation only - it creates nothing. */
export function diagnosticsLocations(
  appDir: string,
  env: NodeJS.ProcessEnv = process.env,
  platform: NodeJS.Platform = process.platform,
  home: string = homedir(),
): DiagnosticsLocations {
  const tauri = loadTauriConfig(appDir);
  const dataRoot = installedDataRoot(platform, env, home);
  const configured = configuredAppDataOverride(tauri.appDirectoriesOverride, dataRoot, home);
  const installedAppData = configured ?? join(dataRoot, tauri.identifier);
  const installed = join(installedAppData, "diagnostics");
  const override = env.PYLAIR_APP_DATA_DIR || null;
  return {
    identifier: tauri.identifier,
    dev: override ? join(override, "diagnostics") : installed,
    installed,
    override,
  };
}

export function diagnosticsPath(appDir: string): number {
  const loc = diagnosticsLocations(appDir);
  const exists = (p: string) => (existsSync(p) ? "exists" : "not created yet");
  ui.header(
    `diagnostics for ${loc.identifier}`,
    [
      ["dev", `${loc.dev} (${exists(loc.dev)})`],
      ["installed", `${loc.installed} (${exists(loc.installed)})`],
    ],
    [
      `dev: ${loc.dev} (${exists(loc.dev)})`,
      `installed: ${loc.installed} (${exists(loc.installed)})`,
    ],
  );
  ui.line("per OS:");
  ui.rows(
    [
      ["windows", `%APPDATA%\\${loc.identifier}\\diagnostics`],
      ["macos", `~/Library/Application Support/${loc.identifier}/diagnostics`],
      ["linux", `$XDG_DATA_HOME/${loc.identifier}/diagnostics (or ~/.local/share)`],
    ],
    4,
  );
  if (loc.override) ui.note("dev uses the PYLAIR_APP_DATA_DIR debug override from this environment");
  else if (loc.installed.includes("<install-dir>"))
    ui.note("tauri.conf.json uses a relative appDirectoriesOverride; it is shown from <install-dir>");
  else ui.note("debug dev builds use the installed location unless PYLAIR_APP_DATA_DIR is set");
  return 0;
}
