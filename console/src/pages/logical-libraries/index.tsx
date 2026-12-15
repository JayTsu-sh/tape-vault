import React from 'react';
import { Card, Typography } from 'antd';
import { useLibraryContext } from '@/context/LibraryContext';
import { MonoText } from '@/components/MonoText';

const LogicalLibrariesPage: React.FC = () => {
  const { selectedLibrary } = useLibraryContext();
  return (
    <Card style={{ borderColor: '#e0e7ef', borderRadius: 6 }} title="逻辑带库">
      <Typography.Text type="secondary">
        当前选中物理带库: <MonoText>{selectedLibrary ?? '-'}</MonoText>
      </Typography.Text>
    </Card>
  );
};

export default LogicalLibrariesPage;
