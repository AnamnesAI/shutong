import { defineConfig } from 'vitepress'

const base = process.env.DOCS_BASE || '/'

export default defineConfig({
  lang: 'zh-CN',
  title: 'Shutong 书童',
  description: 'Local-first long-term memory kernel & MCP server for AI coding agents.',
  base,
  cleanUrls: true,
  ignoreDeadLinks: false,
  srcExclude: [
    'README.md',
    'logo/logo-design-spec.md',
    'logo/*-prompt.md',
    'logo/draft-3variants.html',
  ],
  head: [
    ['link', { rel: 'icon', type: 'image/png', href: `${base}logo.png` }],
  ],
  themeConfig: {
    logo: '/logo.png',
    search: {
      provider: 'local',
    },
    nav: [
      { text: '快速开始', link: '/CLI-GUIDE#快速接入三步' },
      { text: 'CLI 手册', link: '/CLI-GUIDE' },
      {
        text: '架构与协议',
        items: [
          { text: 'MCP 协议设计 (53 Tools)', link: '/MCP-RUST-DESIGN' },
          { text: 'HTTP API 清单 (289 Routes)', link: '/API-INVENTORY' },
          { text: '远程接入与安全', link: '/REMOTE_ACCESS' },
          { text: '多端同步协议', link: '/SYNC-PROTOCOL' },
          { text: '数据归属设计', link: '/DATA-OWNERSHIP' },
          { text: '存储演进说明', link: '/STORAGE-EVOLUTION' },
          { text: '版本更新与双回滚', link: '/UPGRADE-BACKUP-RESTORE' },
          { text: '前端 UI 风格规范', link: '/UI-STYLE-GUIDE' },
          { text: '后端代码规范', link: '/BACKEND-CODING-STANDARDS' },
        ],
      },
      { text: '检索评测', link: '/evals/' },
    ],
    sidebar: [
      {
        text: '快速上手',
        items: [
          { text: '文档总览', link: '/' },
          { text: 'CLI 使用手册 (st-cli)', link: '/CLI-GUIDE' },
          { text: '远程接入与安全', link: '/REMOTE_ACCESS' },
        ],
      },
      {
        text: '核心协议与接口',
        items: [
          { text: 'MCP 协议设计', link: '/MCP-RUST-DESIGN' },
          { text: 'HTTP API 清单', link: '/API-INVENTORY' },
          { text: '多端同步协议', link: '/SYNC-PROTOCOL' },
        ],
      },
      {
        text: '架构与存储',
        items: [
          { text: '数据归属设计', link: '/DATA-OWNERSHIP' },
          { text: '存储演进说明', link: '/STORAGE-EVOLUTION' },
          { text: '版本更新与双回滚', link: '/UPGRADE-BACKUP-RESTORE' },
        ],
      },
      {
        text: '开发规范',
        items: [
          { text: '前端 UI 风格规范', link: '/UI-STYLE-GUIDE' },
          { text: '后端代码规范', link: '/BACKEND-CODING-STANDARDS' },
        ],
      },
      {
        text: '评测与品牌',
        items: [
          { text: '检索评测脚本', link: '/evals/' },
          { text: '品牌标识规范', link: '/logo/' },
        ],
      },
    ],
    outline: {
      level: [2, 3],
      label: '本页目录',
    },
    docFooter: {
      prev: '上一页',
      next: '下一页',
    },
  },
})
