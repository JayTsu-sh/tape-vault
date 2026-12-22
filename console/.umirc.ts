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
    { path: '/libraries/:serial/manage', component: '@/pages/library-manage' },
    { path: '/media-groups', component: '@/pages/media-groups' },
    { path: '/storage-pools', component: '@/pages/storage-pools' },
    { path: '/libraries', component: '@/pages/libraries' },
    { path: '/logical-libraries', component: '@/pages/logical-libraries' },
    { path: '/drives', component: '@/pages/drives' },
    { path: '/ie-slots', component: '@/pages/ie-slots' },
    { path: '/tapes', component: '@/pages/tapes' },
    { path: '/pools', redirect: '/storage-pools' },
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
