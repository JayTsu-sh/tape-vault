import React from 'react';

export type StatusPillTone = 'ok' | 'error' | 'warning' | 'neutral';

export interface StatusPillProps {
  tone: StatusPillTone;
  children: React.ReactNode;
}

export const StatusPill: React.FC<StatusPillProps> = ({ tone, children }) => {
  return <span className={`tv-status-pill tv-status-pill--${tone}`}>{children}</span>;
};
