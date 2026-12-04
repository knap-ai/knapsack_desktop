import { inlineSpellingPlugin } from 'src/utils/inlineSpelling'
import React, { useState, useEffect } from 'react'
import ReactMarkdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import rehypeSanitize from 'rehype-sanitize'
import { rehypeMeetingTables } from 'src/utils/meetingNotesTables'

import './markdown-styles.css'

interface MarkdownDisplayProps {
  markdown: string
  spellingNames?: string[]
  onSpellingClick?: (from: number, to: number) => void
  className?: string
  onChange?: (updatedMarkdown: string) => void
  isTaskActionable?: (taskText: string) => boolean
  taskActionHref?: (taskText: string) => string
  onTaskAction?: (taskText: string) => void
}

const markdownNodeText = (node: unknown): string => {
  if (!node || typeof node !== 'object') return ''
  const markdownNode = node as { value?: unknown; children?: unknown[] }
  if (typeof markdownNode.value === 'string') return markdownNode.value
  if (!Array.isArray(markdownNode.children)) return ''
  return markdownNode.children.map(markdownNodeText).join('')
}

const isMarkdownTaskListItem = (node: unknown): boolean => {
  if (!node || typeof node !== 'object') return false
  const element = node as {
    properties?: { className?: unknown }
    children?: { tagName?: unknown; properties?: { type?: unknown } }[]
  }
  const classNames = Array.isArray(element.properties?.className)
    ? element.properties?.className
    : [element.properties?.className]
  if (classNames.includes('task-list-item')) return true
  return element.children?.some(child =>
    child?.tagName === 'input' && child.properties?.type === 'checkbox'
  ) === true
}

const renderedNodeText = (node: React.ReactNode): string => {
  if (typeof node === 'string' || typeof node === 'number') return String(node)
  if (!React.isValidElement(node)) return ''
  return React.Children.toArray((node.props as { children?: React.ReactNode }).children)
    .map(renderedNodeText)
    .join('')
}

const findRenderedCheckbox = (node: React.ReactNode): React.ReactElement | null => {
  if (!React.isValidElement(node)) return null
  if (node.type === 'input' && (node.props as { type?: string }).type === 'checkbox') return node
  for (const child of React.Children.toArray((node.props as { children?: React.ReactNode }).children)) {
    const checkbox = findRenderedCheckbox(child)
    if (checkbox) return checkbox
  }
  return null
}

const removeRenderedNode = (
  node: React.ReactNode,
  target: React.ReactElement | null,
): React.ReactNode => {
  if (node === target) return null
  if (!React.isValidElement(node)) return node
  const element = node as React.ReactElement<{ children?: React.ReactNode }>
  const children = React.Children.toArray(element.props.children)
  if (children.length === 0) return element
  return React.cloneElement(
    element,
    undefined,
    ...children.map(child => removeRenderedNode(child, target)).filter(child => child != null),
  )
}

const sliceRenderedNodeFrom = (node: React.ReactNode, offset: number): React.ReactNode => {
  if (typeof node === 'string' || typeof node === 'number') {
    return String(node).slice(Math.max(0, offset))
  }
  if (!React.isValidElement(node)) return offset <= 0 ? node : null

  const element = node as React.ReactElement<{ children?: React.ReactNode }>
  const children = React.Children.toArray(element.props.children)
  if (children.length === 0) return offset <= 0 ? element : null

  let remaining = Math.max(0, offset)
  const slicedChildren: React.ReactNode[] = []
  children.forEach((child) => {
    if (remaining === 0) {
      slicedChildren.push(child)
      return
    }
    const length = renderedNodeText(child).length
    if (remaining >= length) {
      remaining -= length
      return
    }
    slicedChildren.push(sliceRenderedNodeFrom(child, remaining))
    remaining = 0
  })

  return React.cloneElement(element, undefined, ...slicedChildren)
}

const sliceRenderedNodesFrom = (nodes: React.ReactNode[], offset: number): React.ReactNode[] => {
  let remaining = Math.max(0, offset)
  const sliced: React.ReactNode[] = []
  nodes.forEach((node) => {
    if (remaining === 0) {
      sliced.push(node)
      return
    }
    const length = renderedNodeText(node).length
    if (remaining >= length) {
      remaining -= length
      return
    }
    sliced.push(sliceRenderedNodeFrom(node, remaining))
    remaining = 0
  })
  return sliced
}

const splitOwnedActionItem = (
  renderedText: string,
): { owner: string; descriptionOffset: number } | null => {
  const match = renderedText.match(/^\s*(.+?)\s+(?:—|–|-)\s+/)
  if (!match) return null
  return { owner: match[1].trim(), descriptionOffset: match[0].length }
}

const MarkdownDisplay: React.FC<MarkdownDisplayProps> = ({
  markdown = '',
  spellingNames = [],
  onSpellingClick,
  className = '',
  onChange,
  isTaskActionable,
  taskActionHref,
  onTaskAction,
}) => {

  const [content, setContent] = useState(markdown);

  // – "[ ] Cooper: Update the pitch deck to include more compliance content and a bigger story for investors."


  useEffect(() => {
    setContent(markdown)
  }, [markdown])

  // No longer needed since we're using the task text directly

  const handleCheckboxToggle = (taskText: string, checked: boolean) => {
    console.log("handle toggle:", taskText, checked)

    let newContent = content
    console.log("content: ", newContent)
    console.log("taskText: ", taskText)
    console.log("taskText substr: ", taskText.substring(4))

    const position = newContent.indexOf(taskText)

    console.log(position)
    if (position !== -1) {
      // Create the replacement with the new checkbox state
      const newCheckboxPrefix = checked ? '\\[x\\]' : '\\[ \\]';
      const replacement = `${newCheckboxPrefix} ${taskText.substring(4)}`
      console.log("replacement: ", replacement)

      // Replace just this occurrence
      newContent =
        newContent.substring(0, position) +
        replacement +
        newContent.substring(position + taskText.length)

      console.log("newContent: ", newContent)

      setContent(newContent)
      if (onChange) {
        onChange(newContent)
      }
    }
  }

  return (
    <div className={`markdown-content ${className}`}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        rehypePlugins={[rehypeMeetingTables, rehypeSanitize, ...(onSpellingClick ? [inlineSpellingPlugin(content, spellingNames)] : [])]}
        components={{
          span: ({ node, children, ...other }) => {
            const from = Number(node?.properties?.dataSpellingFrom), to = Number(node?.properties?.dataSpellingTo)
            return onSpellingClick && Number.isInteger(from) && Number.isInteger(to) && from >= 0 && to > from && to <= content.length
              ? <button type="button" className="meeting-spelling-match underline decoration-dotted text-inherit" aria-label={`Correct spelling: ${content.slice(from, to)}`} onClick={() => onSpellingClick(from, to)}>{children}</button>
              : <span {...other}>{children}</span>
          },
          h1: ({ node, ...props }) => <h1 className="text-lg font-InterTight font-bold mt-2 leading-7" {...props} />,
          h2: ({ node, ...props }) => <h2 className="uppercase font-InterTight text-sm font-bold leading-6 mt-2" {...props} />,
          h3: ({ node, ...props }) => <h3 className="text-base font-medium mt-2 mb-2" {...props} />,
          h4: ({ node, ...props }) => <h4 className="text-sm font-bold mt-2 mb-1" {...props} />,
          h5: ({ node, ...props }) => <h5 className="text-sm font-semibold mt-2 mb-1" {...props} />,
          h6: ({ node, ...props }) => <h6 className="text-sm font-medium mt-2 mb-1" {...props} />,
          p: ({ node, ...props }) => <p className="my-3" {...props} />,
          ul: ({ node, ...props }) => <ul className="list-disc pl-6 mt-1 mb-1" {...props} />,
          ol: ({ node, ...props }) => <ol className="list-decimal pl-6 my-3" {...props} />,
          li: ({ node, ...props }) => {
            const taskText = markdownNodeText(node).replace(/^\s*\[[ xX]\]\s*/, '').trim()
            const isGfmTaskItem = isMarkdownTaskListItem(node)
            if (
              isGfmTaskItem &&
              taskText &&
              onTaskAction &&
              (!isTaskActionable || isTaskActionable(taskText))
            ) {
              const children = React.Children.toArray(props.children)
              const checkbox = children.map(findRenderedCheckbox).find(Boolean) || null
              const taskContent = children
                .map(child => removeRenderedNode(child, checkbox))
                .filter(child => child != null)
              const renderedTaskText = taskContent.map(renderedNodeText).join('')
              const ownedAction = splitOwnedActionItem(renderedTaskText)
              const renderedDescription = ownedAction
                ? sliceRenderedNodesFrom(taskContent, ownedAction.descriptionOffset)
                : taskContent

              return (
                <li {...props} className="mb-1 flex items-start markdown-task-action-item">
                  {checkbox}
                  <a
                    href={taskActionHref?.(taskText) || `knapsack://prompt/${encodeURIComponent(taskText)}`}
                    className={`markdown-task-action${ownedAction ? ' markdown-task-action--owned' : ''}`}
                    onClick={(event) => {
                      event.preventDefault()
                      onTaskAction(taskText)
                    }}
                    title="Open this action item in meeting chat"
                  >
                    {ownedAction ? (
                      <>
                        <span className="markdown-task-action__owner">
                          <strong>{ownedAction.owner}</strong><span aria-hidden="true"> —</span>
                        </span>
                        <span className="markdown-task-action__description">
                          {renderedDescription}
                        </span>
                      </>
                    ) : taskContent}
                  </a>
                </li>
              )
            }

            const isTaskListItem =
              (node?.children?.[0]?.type === 'text' && node?.children?.[0]?.value?.includes('[ ] ')) ||
              (node?.children?.[0]?.type === 'text' && node?.children?.[0]?.value?.includes('[x] '))

            if (isTaskListItem) {
              // Get the text content and determine if it's checked
              const textContent = (node.children[0] as any).value
              const isChecked = textContent.startsWith('[x] ')

              // Extract the task text without the checkbox prefix
              const taskText = textContent.substring(4)

              return (
                <li className="mb-1 flex items-start">
                  <input
                    type="checkbox"
                    checked={isChecked}
                    onChange={() => handleCheckboxToggle(textContent, !isChecked)}
                    className="mt-1 mr-2"
                  />
                  <span className={isChecked ? "line-through text-gray-500" : ""}>
                    {taskText}
                  </span>
                </li>
              )
            }

            return <li className="mb-1" {...props} />;
          },
          table: ({ node, ...props }) => (
            <div className="markdown-table-scroll overflow-x-auto my-4">
              <table className="min-w-full" {...props} />
            </div>
          ),
          thead: ({ node, ...props }) => <thead className="text-white bg-ks-gunpowder-900" {...props} />,
          tbody: ({ node, ...props }) => <tbody className="[&>tr:nth-child(odd)]:bg-ks-gunpowder-200" {...props} />,
          tr: ({ node, ...props }) => <tr className="" {...props} />,
          th: ({ node, ...props }) => <th className="px-4 py-2 text-left font-semibold" {...props} />,
          td: ({ node, ...props }) => <td className="px-4 py-2" {...props} />,
          a: ({ node, ...props }) => <a className="text-blue-600 hover:underline" target="_blank" rel="noopener noreferrer" {...props} />,
          blockquote: ({ node, ...props }) => <blockquote className="pl-4 text-gray-700 my-3" {...props} />,
          code: ({ node, children, ...props }) => {
            const isBlock = String(children).includes('\n')
            return (
              <code
                className={isBlock
                  ? 'block bg-gray-100 p-3 rounded text-sm font-mono overflow-x-auto my-3'
                  : 'bg-gray-100 px-1 py-0.5 rounded text-[0.9em] font-mono break-words'}
                {...props}
              >
                {children}
              </code>
            )
          },
          pre: ({ node, ...props }) => <pre className="bg-gray-100 p-3 rounded overflow-x-auto my-3" {...props} />,
          hr: ({ node, ...props }) => <hr className="my-6" {...props} />,
          img: ({ node, ...props }) => <img className="max-w-full h-auto my-4" {...props} alt={props.alt || ''} />
        }}
      >
        {content}
      </ReactMarkdown>
    </div>
  )
}

export default MarkdownDisplay
