/**
 * The "today" line of a model turn's system prompt. A model has no clock: left
 * alone it dates a task from its training data (a due date two years in the
 * past). The line is computed per turn from the clock, never kept in run state,
 * and appended at the very END of the system prompt so the cached prefix stays
 * byte-identical between turns. Pure apart from the optional `raisin.context`
 * read in {@link callerTimeZone}.
 */

function validZone(z) {
  if (typeof z !== 'string' || !z.trim() || /^[+-]\d/.test(z.trim())) return null;
  const t = z.trim();
  // The function runtime (QuickJS) has no Intl: accept a well-formed IANA name there instead of validating it.
  if (!hasIntl()) return /^(UTC|GMT|[A-Za-z_]+(\/[A-Za-z0-9_+-]+)+)$/.test(t) ? t : null;
  try {
    new Intl.DateTimeFormat('en-US', { timeZone: t });
    return t;
  } catch (_) {
    return null;
  }
}

function hasIntl() {
  return typeof Intl !== 'undefined' && typeof Intl.DateTimeFormat === 'function';
}

const WEEKDAYS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
const pad = (n) => String(n).padStart(2, '0');

const isObj = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);

/**
 * The zone a person stored, from the caller or their user node (the same keys
 * as Studio's automations/tz-default readProfileTimezone): timezone, time_zone,
 * tz, preferences.timezone, preferences.time_zone, data.timezone (a profile
 * node's bag). '' when none is valid.
 */
export function readProfileTimezone(...sources) {
  for (const src of sources) {
    if (!isObj(src)) continue;
    const props = isObj(src.properties) ? src.properties : src;
    const prefs = isObj(props.preferences) ? props.preferences : {};
    // `data` is a raisin:ProfileData node's free-form bag (<home>/profile/public), where an app keeps self-service preferences.
    const data = isObj(props.data) ? props.data : {};
    for (const v of [props.timezone, props.time_zone, props.tz, prefs.timezone, prefs.time_zone, data.timezone]) {
      const z = validZone(v);
      if (z) return z;
    }
  }
  return '';
}

/** The person's zone when the run context carries one; null otherwise. */
export function callerTimeZone(ctx) {
  return readProfileTimezone(ctx && ctx.caller, ctx) || null;
}

const perRun = new Map(); // run id -> zone ('' = looked, none): one user-node read per run
const PER_RUN_MAX = 200;

/**
 * The person's zone for a run: the caller on raisin.context, else their user
 * node (caller.home / user_path in raisin:access_control), read once per run.
 * Never throws; null when unknown.
 */
export async function resolveRunTimeZone(rt, runId) {
  const ctx = rt && rt.context;
  const direct = callerTimeZone(ctx);
  if (direct) return direct;
  if (runId && perRun.has(runId)) return perRun.get(runId) || null;
  let zone = '';
  try {
    const c = ctx && ctx.caller;
    const home = c && ((typeof c.home === 'string' && c.home.trim()) || (typeof c.user_path === 'string' && c.user_path.trim()));
    if (home && rt.nodes && rt.nodes.get) {
      zone = readProfileTimezone(await rt.nodes.get('raisin:access_control', home));
      // Self-service preferences live on the person's profile node (core provisions <home>/profile/public).
      if (!zone) zone = readProfileTimezone(await rt.nodes.get('raisin:access_control', `${home.replace(/\/+$/, '')}/profile/public`));
    }
  } catch (_) { /* no profile zone */ }
  if (runId) {
    if (perRun.size >= PER_RUN_MAX) perRun.delete(perRun.keys().next().value);
    perRun.set(runId, zone);
  }
  return zone || null;
}

/**
 * Person's zone, then the explicit fallbacks in order (an agent's own `timezone`, then the installation default the host
 * supplies as the agent's `default_timezone`), then the server's, then UTC. The engine knows no host paths: a host puts
 * its tenant default on the agent node and this chain reads it.
 */
export function resolveTimeZone(...candidates) {
  for (const z of candidates) { const v = validZone(z); if (v) return v; }
  let server = null;
  try { if (hasIntl()) server = Intl.DateTimeFormat().resolvedOptions().timeZone; } catch (_) { /* no Intl zone */ }
  return validZone(server) || 'UTC';
}

/** "Today is Tuesday, 2026-12-15, 22:58 (Europe/Zurich)." */
export function todayLine(now, timeZone) {
  const date = now instanceof Date ? now : new Date(now);
  const zone = resolveTimeZone(timeZone);
  if (!hasIntl()) {
    // No Intl (QuickJS): state the UTC instant and name the person's zone; the model converts.
    const d = date;
    const utc = `${WEEKDAYS[d.getUTCDay()]}, ${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}, ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())} UTC`;
    return `Today is ${utc}; the person's time zone is ${zone}. Use this date for anything relative to now (due dates, "tomorrow", "next week"); never assume another year.`;
  }
  const parts = {};
  for (const p of new Intl.DateTimeFormat('en-US', {
    timeZone: zone, weekday: 'long', year: 'numeric', month: '2-digit', day: '2-digit',
    hour: '2-digit', minute: '2-digit', hourCycle: 'h23',
  }).formatToParts(date)) parts[p.type] = p.value;
  return `Today is ${parts.weekday}, ${parts.year}-${parts.month}-${parts.day}, ${parts.hour}:${parts.minute} (${zone}). Use this date for anything relative to now (due dates, "tomorrow", "next week"); never assume another year.`;
}
