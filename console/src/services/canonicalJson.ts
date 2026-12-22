function compareCodePoints(a: string, b: string): number {
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    const cpA = a.codePointAt(i)!;
    const cpB = b.codePointAt(j)!;
    if (cpA !== cpB) {
      return cpA - cpB;
    }
    i += cpA > 0xffff ? 2 : 1;
    j += cpB > 0xffff ? 2 : 1;
  }
  return a.length - b.length;
}

function serializeValue(value: unknown): string {
  if (value === null) {
    return 'null';
  }
  if (typeof value === 'boolean') {
    return value ? 'true' : 'false';
  }
  if (typeof value === 'number') {
    if (!Number.isFinite(value)) {
      throw new TypeError(`Cannot serialize non-finite number in canonical JSON: ${String(value)}`);
    }
    return Object.is(value, -0) ? '0' : JSON.stringify(value);
  }
  if (typeof value === 'string') {
    return JSON.stringify(value);
  }
  if (Array.isArray(value)) {
    const parts = value.map((item) => {
      if (item === undefined) {
        throw new TypeError('Cannot serialize undefined array element in canonical JSON');
      }
      return serializeValue(item);
    });
    return `[${parts.join(',')}]`;
  }
  if (typeof value === 'object') {
    const record = value as Record<string, unknown>;
    const keys = Object.keys(record).sort(compareCodePoints);
    const entries: string[] = [];
    for (const key of keys) {
      const prop = record[key];
      if (prop === undefined) {
        continue;
      }
      entries.push(`${JSON.stringify(key)}:${serializeValue(prop)}`);
    }
    return `{${entries.join(',')}}`;
  }
  throw new TypeError(`Unsupported value type in canonical JSON: ${typeof value}`);
}

/**
 * Deterministic canonical JSON serializer matching ltfsd's serde_json::Value::to_string()
 * constraint: compact (no whitespace), object keys recursively sorted by Unicode code point,
 * rejecting non-finite numbers (NaN/Infinity).
 */
export function serializeCanonicalJson(value: unknown): string {
  return serializeValue(value);
}
