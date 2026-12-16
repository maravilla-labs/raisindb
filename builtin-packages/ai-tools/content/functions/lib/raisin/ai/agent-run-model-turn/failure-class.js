/**
 * What kind of failure a thrown model-turn error is. The runtime records the class on the operation, and the chat
 * words it for the person, so the class must say WHOSE fault it was:
 *   - 'internal': an exception in our own function code (ReferenceError, TypeError, ...). Never the provider's fault.
 *   - 'config':   no provider / model / configuration to call. Retrying cannot help.
 *   - 'request':  the provider refused OUR request (400/413/422, "maximum number of items", context too long, invalid
 *                 schema). Retrying the same request cannot help; it is not the service being busy.
 *   - 'rate_limit': 429 / rate limit. 'upstream': 5xx, overloaded, timeout, connection trouble: worth a retry later.
 *   - otherwise the error's own class (rate_limited, timeout, transient, malformed_output, unauthorized, ...), or
 *     'provider' for an HTTP / provider failure with no more specific class (the runtime reports it as upstream).
 * The raw message stays in the returned `message` (logs and run events); only the class changes.
 */
const CODE_ERRORS = new Set(['ReferenceError', 'TypeError', 'SyntaxError', 'RangeError', 'EvalError', 'URIError']);
const CONFIG_TEXT = /configuration not found|config(?:uration)? (?:is )?missing|no (?:ai )?provider|no model|model '[^']*' not found|provider '[^']*' not (?:found|configured)|not found in tenant configuration|is not configured/i;
const REQUEST_TEXT = /maximum number of items|\binvalid[_ ](?:request|schema|tool|function|parameter)|\bbad request\b|context.?length|maximum context|too many tools|too many tokens|reduce the length|\bhttp (?:400|413|422)\b|\bstatus(?: code)?:? ?(?:400|413|422)\b|\b(?:400|413|422)\b[^a-z0-9]*(?:bad|invalid|unprocessable|payload)/i;
const RATE_TEXT = /\bhttp 429\b|\b429\b|rate.?limit|too many requests|quota/i;
const UPSTREAM_TEXT = /\bhttp 5\d\d\b|\b5\d\d (?:internal|bad gateway|service|gateway)|overloaded|unavailable|timed? ?out|econnreset|connection (?:reset|refused|closed)|upstream|\bbusy\b/i;
const PROVIDER_TEXT = /\bhttp \d{3}\b|api request failed|backend error|ai fallback failed|completion failed|context.?length|maximum context|rate.?limit|timed? ?out/i;

export function classifyTurnFailure(err) {
  const name = err && (err.name || (err.constructor && err.constructor.name));
  if (CODE_ERRORS.has(name) && !(err && err.error_class === 'malformed_output')) return 'internal';
  const own = err && typeof err.error_class === 'string' ? err.error_class : '';
  if (own === 'config' || own === 'unauthorized') return own;
  const text = String((err && err.message) || err || '');
  if (CONFIG_TEXT.test(text) && !PROVIDER_TEXT.test(text)) return 'config';
  if (REQUEST_TEXT.test(text) && !RATE_TEXT.test(text)) return 'request';
  if (own === 'rate_limited' || own === 'rate_limit' || RATE_TEXT.test(text)) return 'rate_limit';
  if (own === 'timeout' || own === 'transient' || UPSTREAM_TEXT.test(text)) return 'upstream';
  if (own && own !== 'not_found' && own !== 'tool_error') return own;
  return 'provider';
}
