import { defineConfig } from 'vitepress'
import { withMermaid } from 'vitepress-plugin-mermaid'

const base = process.env.VITEPRESS_BASE || '/ChatChatBridge/'

export default withMermaid(
  defineConfig({
    base,
    lang: 'zh-CN',
    title: 'CCB 文档',
    description: 'ChatChatBridge（CCB）多平台 × 多 Agent 桥接文档',
    cleanUrls: true,
    srcExclude: ['README.md', 'running.md', 'handoff.md', 'plan/**'],
    rewrites: {
      'users/README.md': 'users/index.md',
      'plugin-developers/README.md': 'plugin-developers/index.md',
      'developers/README.md': 'developers/index.md'
    },
    themeConfig: {
      nav: [
        { text: '用户文档', link: '/users/' },
        { text: '插件开发者', link: '/plugin-developers/' },
        { text: 'CCB 开发者', link: '/developers/' },
        {
          text: 'GitHub',
          link: 'https://github.com/DataEraserC/ChatChatBridge'
        }
      ],
      sidebar: {
        '/users/': [
          {
            text: '用户文档',
            items: [
              { text: '文档首页', link: '/users/' },
              { text: '快速开始', link: '/users/getting-started' },
              { text: '配置与密钥', link: '/users/configuration' }
            ]
          },
          {
            text: '官方适配器',
            items: [
              { text: 'OneBot 11 适配器', link: '/users/official-adapters/onebot' },
              { text: 'Discord 适配器', link: '/users/official-adapters/discord' },
              { text: 'ACP Agent 适配器', link: '/users/official-adapters/acp-agent' }
            ]
          },
          {
            text: '运维',
            items: [{ text: '运行、验证与排查', link: '/users/operations' }]
          }
        ],
        '/plugin-developers/': [
          {
            text: '插件开发者文档',
            items: [
              { text: '文档首页', link: '/plugin-developers/' },
              { text: '插件协议与 manifest', link: '/plugin-developers/protocol' },
              { text: '能力与宿主语义', link: '/plugin-developers/capabilities' },
              { text: '示例、测试与接入', link: '/plugin-developers/testing' }
            ]
          }
        ],
        '/developers/': [
          {
            text: 'CCB 开发者文档',
            items: [
              { text: '文档首页', link: '/developers/' },
              { text: '架构与消息模型', link: '/developers/architecture' },
              { text: '外部适配器协议', link: '/developers/adapter-protocol' },
              { text: '配置、数据库与热更新', link: '/developers/config-and-storage' },
              { text: '开发与发布流程', link: '/developers/contributing' }
            ]
          }
        ]
      },
      docFooter: {
        prev: '上一页',
        next: '下一页'
      },
      outline: {
        level: [2, 3],
        label: '本页目录'
      },
      lastUpdated: {
        text: '最后更新于'
      },
      search: {
        provider: 'local'
      },
      footer: {
        message: 'CCB（ChatChatBridge）文档',
        copyright: 'Released under the repository license'
      }
    }
  })
)