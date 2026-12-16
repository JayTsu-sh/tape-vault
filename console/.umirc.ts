import { defineConfig } from 'umi';

export default defineConfig({
  title: 'Tape Vault 磁带库管理平台',
  base: '/console/',
  publicPath: '/console/',
  history: {
    type: 'browser',
  },
  hash: true,
  npmClient: 'npm',
  routes: [
    { path: '/', redirect: '/overview' },
    { path: '/resources', redirect: '/overview' },
    { path: '/overview', component: '@/pages/overview' },
    { path: '/libraries', component: '@/pages/libraries' },
    { path: '/logical-libraries', component: '@/pages/logical-libraries' },
    { path: '/drives', component: '@/pages/drives' },
    { path: '/ie-slots', component: '@/pages/ie-slots' },
    { path: '/tapes', component: '@/pages/tapes' },
    { path: '/pools', component: '@/pages/pools' },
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
