import {mkdir, readdir, rm, writeFile} from 'node:fs/promises'
import {dirname, join, resolve} from 'node:path'
import {existsSync} from 'node:fs'
import type {DocsEnvelope} from '@napl-lang/sdk'
import {
  parseReferenceModules,
  referenceModuleTitle,
  type ReferenceFence,
  type ReferenceModule,
} from './reference-envelope-types'
import {REFERENCE_SECTION_CLOSE, referenceSectionOpen} from './remark-reference-hover'

function findRepoRoot(from: string): string {
  let dir = from
  while (true) {
    if (existsSync(resolve(dir, 'pnpm-workspace.yaml'))) return dir
    const parent = dirname(dir)
    if (parent === dir) return from
    dir = parent
  }
}

const repoRoot = findRepoRoot(process.cwd())
const referenceDir = join(repoRoot, 'apps/site/content/docs/reference')

function frontmatter(fields: Record<string, string>): string {
  const lines = Object.entries(fields).map(([key, value]) => `${key}: ${JSON.stringify(value)}`)
  return `---\n${lines.join('\n')}\n---\n\n`
}

function skipBlankLines(lines: readonly string[], from: number): number {
  let cursor = from
  while (cursor < lines.length && lines[cursor]?.trim() === '') cursor += 1
  return cursor
}

function linesAfterTitle(markdown: string): readonly string[] {
  const lines = markdown.trim().split('\n')
  const start = lines[0]?.startsWith('# ') === true ? 1 : 0
  return lines.slice(skipBlankLines(lines, start))
}

function firstParagraph(lines: readonly string[]): {text: string; end: number} {
  const blank = lines.findIndex((line) => line.trim() === '')
  const end = blank === -1 ? lines.length : blank
  const text = lines
    .slice(0, end)
    .map((line) => line.trim())
    .join(' ')
  return {text, end}
}

function modulePreamble(module: ReferenceModule): string {
  const rest = linesAfterTitle(module.markdown)
  const description = module.description.trim()
  if (description.length === 0) return rest.join('\n').trim()
  const {text, end} = firstParagraph(rest)
  if (text !== description) return rest.join('\n').trim()
  return rest.slice(skipBlankLines(rest, end)).join('\n').trim()
}

function fenceIdentity(fence: ReferenceFence): string {
  return fence.lines ? fence.lines.join('-') : fence.markdown
}

export function wrappedReferenceFences(modules: readonly ReferenceModule[]): ReferenceFence[] {
  return modules.flatMap((module) => {
    const seen = new Set<string>()
    return module.sections.flatMap((section) =>
      section.fences.filter((fence) => {
        if (fence.markdown.trim().length === 0) return false
        const identity = fenceIdentity(fence)
        if (seen.has(identity)) return false
        seen.add(identity)
        return true
      }),
    )
  })
}

function sectionBody(module: ReferenceModule): string {
  const parts: string[] = []
  const preamble = modulePreamble(module)
  if (preamble.length > 0) parts.push(preamble)
  for (const fence of wrappedReferenceFences([module])) {
    parts.push(`${referenceSectionOpen(fence.id)}\n\n${fence.markdown.trim()}\n\n${REFERENCE_SECTION_CLOSE}`)
  }
  return `${parts.join('\n\n')}\n`
}

function isDocumented(module: ReferenceModule): boolean {
  if (module.description.trim().length > 0) return true
  if (modulePreamble(module).length > 0) return true
  return wrappedReferenceFences([module]).length > 0
}

function moduleFile(module: ReferenceModule): string {
  const title = referenceModuleTitle(module)
  const front = frontmatter({
    title,
    description: module.description,
    promptPath: module.promptPath,
  })
  return `${front}${sectionBody(module)}`
}

function indexFile(modules: readonly ReferenceModule[]): string {
  const front = frontmatter({
    title: 'Reference',
    description: 'Every module that carries docs fences, generated from napl q.',
  })
  const cards = modules
    .map((module) => {
      const title = referenceModuleTitle(module)
      const description =
        module.description.length > 0 ? ` description="${module.description.replace(/"/g, '&quot;')}"` : ''
      return `  <Card title="${title.replace(/"/g, '&quot;')}"${description} href="/docs/reference/${module.name}" />`
    })
    .join('\n')
  return `${front}<Cards>\n${cards}\n</Cards>\n`
}

function metaFile(modules: readonly ReferenceModule[]): string {
  const pages = ['index', ...modules.map((module) => module.name)].map((name) => JSON.stringify(name)).join(', ')
  return `{\n  "title": "Reference",\n  "pages": [${pages}]\n}\n`
}

export async function writeReferenceContent(envelope: DocsEnvelope): Promise<ReferenceModule[]> {
  const modules = parseReferenceModules(envelope).filter(isDocumented)
  await mkdir(referenceDir, {recursive: true})
  const existing = await readdir(referenceDir).catch(() => [])
  await Promise.all(existing.map((entry) => rm(join(referenceDir, entry))))
  await writeFile(join(referenceDir, 'meta.json'), metaFile(modules))
  await writeFile(join(referenceDir, 'index.mdx'), indexFile(modules))
  await Promise.all(modules.map((module) => writeFile(join(referenceDir, `${module.name}.md`), moduleFile(module))))
  return modules
}
