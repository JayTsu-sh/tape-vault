import React from 'react';
import { Typography } from 'antd';

export interface MonoTextProps {
  children?: React.ReactNode;
  copyable?: boolean;
  title?: string;
}

export const MonoText: React.FC<MonoTextProps> = ({ children, copyable = false, title }) => {
  if (children === null || children === undefined || children === '') {
    return <span className="tv-mono">-</span>;
  }
  if (copyable && typeof children === 'string') {
    return (
      <Typography.Text className="tv-mono" copyable={{ text: children }} title={title ?? children}>
        {children}
      </Typography.Text>
    );
  }
  return (
    <span className="tv-mono" title={title}>
      {children}
    </span>
  );
};
