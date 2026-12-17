import '@testing-library/jest-dom';

// Polyfill window.matchMedia for Ant Design components in jsdom
Object.defineProperty(window, 'matchMedia', {
  writable: true,
  value: jest.fn().mockImplementation((query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addListener: jest.fn(),
    removeListener: jest.fn(),
    addEventListener: jest.fn(),
    removeEventListener: jest.fn(),
    dispatchEvent: jest.fn(),
  })),
});

// Polyfill ResizeObserver for Ant Design / ProComponents in jsdom
class ResizeObserverMock {
  observe() {}
  unobserve() {}
  disconnect() {}
}

if (typeof window.ResizeObserver === 'undefined') {
  Object.defineProperty(window, 'ResizeObserver', {
    writable: true,
    value: ResizeObserverMock,
  });
}

// Lightweight getComputedStyle mock so Testing Library role queries do not stall
// evaluating thousands of Ant Design 5 CSS-in-JS rules inside jsdom.
Object.defineProperty(window, 'getComputedStyle', {
  writable: true,
  value: (elt: Element) => {
    const inline = (elt as HTMLElement).style;
    return {
      getPropertyValue: (prop: string) => inline?.getPropertyValue?.(prop) ?? '',
      display: inline?.display || 'block',
      visibility: inline?.visibility || 'visible',
      opacity: inline?.opacity || '1',
      pointerEvents: inline?.pointerEvents || 'auto',
      overflow: inline?.overflow || 'visible',
      overflowX: inline?.overflowX || 'visible',
      overflowY: inline?.overflowY || 'visible',
      position: inline?.position || 'static',
      width: inline?.width || '0px',
      height: inline?.height || '0px',
      paddingLeft: '0px',
      paddingRight: '0px',
      paddingTop: '0px',
      paddingBottom: '0px',
      borderLeftWidth: '0px',
      borderRightWidth: '0px',
      borderTopWidth: '0px',
      borderBottomWidth: '0px',
      marginLeft: '0px',
      marginRight: '0px',
      marginTop: '0px',
      marginBottom: '0px',
    } as CSSStyleDeclaration;
  },
});
