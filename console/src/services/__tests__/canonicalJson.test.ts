import { serializeCanonicalJson } from '../canonicalJson';

describe('serializeCanonicalJson', () => {
  it('serializes a ManagementRequest with keys sorted recursively and no whitespace', () => {
    const input = {
      version: 1,
      operation: '550e8400-e29b-41d4-a716-446655440000',
      namespace: '11111111-1111-4111-8111-111111111111',
      library: 'LIB01',
      epoch: 3,
      change: {
        volume: '22222222-2222-4222-8222-222222222222',
        kind: 'media-move',
        destination: 'homeslot',
        barcode: 'T00001L8',
        revision: 1,
        pool: '33333333-3333-4333-8333-333333333333',
      },
    };

    expect(serializeCanonicalJson(input)).toBe(
      '{"change":{"barcode":"T00001L8","destination":"homeslot","kind":"media-move","pool":"33333333-3333-4333-8333-333333333333","revision":1,"volume":"22222222-2222-4222-8222-222222222222"},"epoch":3,"library":"LIB01","namespace":"11111111-1111-4111-8111-111111111111","operation":"550e8400-e29b-41d4-a716-446655440000","version":1}',
    );
  });

  it('preserves array order while sorting keys of objects inside arrays', () => {
    const input = {
      z: [{ b: 2, a: 1 }, { d: 4, c: 3 }],
      a: [3, 1, 2],
    };

    expect(serializeCanonicalJson(input)).toBe(
      '{"a":[3,1,2],"z":[{"a":1,"b":2},{"c":3,"d":4}]}',
    );
  });

  it('handles null, booleans, empty collections, escaped strings, and omits undefined object fields', () => {
    const input = {
      str: 'line1\n"quoted"\\slash',
      emptyObj: {},
      emptyArr: [],
      flag: false,
      nothing: null,
      omitted: undefined,
    };

    expect(serializeCanonicalJson(input)).toBe(
      '{"emptyArr":[],"emptyObj":{},"flag":false,"nothing":null,"str":"line1\\n\\"quoted\\"\\\\slash"}',
    );
  });

  it('rejects NaN, Infinity, and -Infinity anywhere in the payload', () => {
    expect(() => serializeCanonicalJson(Number.NaN)).toThrow();
    expect(() => serializeCanonicalJson(Number.POSITIVE_INFINITY)).toThrow();
    expect(() => serializeCanonicalJson(Number.NEGATIVE_INFINITY)).toThrow();
    expect(() => serializeCanonicalJson({ nested: { bad: Number.NaN } })).toThrow();
    expect(() => serializeCanonicalJson([1, Number.POSITIVE_INFINITY])).toThrow();
  });
});
