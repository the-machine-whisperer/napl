const NOT_A_PAGE = ['GET /app/style.css']

export const served = (source: string): string[] | null => {
  const block = /pub const PAGES: \[\(&str, &str, Access\); (\d+)\] = \[([\s\S]*?)\n\];/.exec(source)
  if (block === null) return null
  const [, count = '', body = ''] = block
  const routes = [...body.matchAll(/\(\s*"([A-Z]+)",\s*"([^"]+)",/g)].map(
    ([, method = '', path = '']) => `${method} ${path}`,
  )
  return routes.length === Number(count) ? routes : null
}

export const template = (method: string, url: string): string => {
  const path = new URL(url).pathname.replace(/^\/app\/p\/[^/]+/, '/app/p/{project}')
  return `${method} ${path}`
}

export const unchecked = (routes: string[], covered: Set<string>): string[] =>
  routes.filter((route) => !NOT_A_PAGE.includes(route) && !covered.has(route))
