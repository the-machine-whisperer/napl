export type Channel = 'email' | 'sms'

export type RenderResult =
  | {ok: true; text: string}
  | {ok: false; error: 'missing-variable' | 'too-long'; detail: string}

export const smsLimit = 160

const placeholder = /\{\{([A-Za-z0-9_]+)\}\}/g

const htmlEntities: Record<string, string> = {'&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'}

export const escapeHtml = (text: string): string => text.replace(/[&<>"']/g, (char) => htmlEntities[char] ?? char)

export const placeholders = (template: string): string[] =>
  Array.from(template.matchAll(placeholder), (match) => match[1])

export const render = (template: string, values: Record<string, string>, channel: Channel): RenderResult => {
  const missing = placeholders(template).find((name) => !(name in values))
  if (missing !== undefined) {
    return {ok: false, error: 'missing-variable', detail: missing}
  }
  const text = template.replace(placeholder, (_match, name: string) =>
    channel === 'email' ? escapeHtml(values[name]) : values[name],
  )
  if (channel === 'sms' && text.length > smsLimit) {
    return {ok: false, error: 'too-long', detail: String(text.length)}
  }
  return {ok: true, text}
}
