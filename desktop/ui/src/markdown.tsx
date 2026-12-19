// Markdown 渲染（marked + DOMPurify 消毒；知识库内容含外部会话语料，必须消毒后 innerHTML）
// h1-h4 渲染时分配确定性 id（h-{出现序}，文档序跨级计数）——对象详情页带
// #c{rowid}/#sec-{section} fragment 打开时按标题文本定位滚动（object.tsx anchorScroll）。
import { useMemo } from 'react'
import { marked } from 'marked'
import DOMPurify from 'dompurify'

marked.setOptions({ breaks: true, gfm: true })

export function Markdown({ text, maxHeight }: { text: string; maxHeight?: number | string }) {
  const html = useMemo(() => {
    if (!text) return ''
    const doc = new DOMParser().parseFromString(marked.parse(text) as string, 'text/html')
    let i = 0
    doc.querySelectorAll('h1,h2,h3,h4').forEach(h => { h.id = `h-${i++}` })
    return DOMPurify.sanitize(doc.body.innerHTML)
  }, [text])
  if (!text) return null
  return (
    <div
      className="md"
      style={maxHeight ? { maxHeight, overflowY: 'auto' } : undefined}
      dangerouslySetInnerHTML={{ __html: html }}
    />
  )
}
