import type {Task} from './tasks.ts'

const entities: Record<string, string> = {'&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'}

export const escapeHtml = (text: string): string => text.replace(/[&<>"']/g, (char) => entities[char] ?? char)

const renderTask = (task: Task): string => {
  const state = task.done ? 'done' : 'open'
  return `<li class="task ${state}" data-id="${task.id}">${escapeHtml(task.title)}</li>`
}

export const renderPage = (tasks: Task[]): string => {
  const open = tasks.filter((task) => !task.done).length
  const items = tasks.length === 0 ? '<p class="empty">No tasks yet.</p>' : `<ul>${tasks.map(renderTask).join('')}</ul>`
  return [
    '<!doctype html>',
    '<html lang="en">',
    '<head><meta charset="utf-8"><title>Tasks</title></head>',
    `<body><h1>Tasks</h1><p class="count">${open} open</p>${items}</body>`,
    '</html>',
  ].join('\n')
}
