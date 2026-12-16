// The isolated preview server injects this marker into its own HTML only.
export const mockMode =
  typeof document !== 'undefined' &&
  !!document.querySelector('meta[name="tape-vault-mode"][content="mock"]');
export const previewPrefix = mockMode ? 'mock.' : '';
