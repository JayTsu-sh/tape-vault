import { defineConfig } from 'umi';

export default defineConfig({
  title: 'Tape Vault 磁带库管理控制台',
  base: '/console/',
  publicPath: '/console/',
  history: {
    type: 'browser',
  },
  hash: true,
  npmClient: 'npm',
  routes: [
    { path: '/', redirect: '/resources' },
    { path: '/resources', component: '@/pages/resources' },
    { path: '/libraries', component: '@/pages/libraries' },
    { path: '/logical-libraries', component: '@/pages/logical-libraries' },
    { path: '/drives', component: '@/pages/drives' },
    { path: '/pools', component: '@/pages/pools' },
    { path: '/tapes', component: '@/pages/tapes' },
    { path: '/tasks', component: '@/pages/tasks' },
  ],
  proxy: {
    '/api': {
      target: process.env.LTFSD_TARGET || 'http://127.0.0.1:7400',
      changeOrigin: true,
      pathRewrite: { '^/api': '' },
    },
  },
});
