import {mkdtempSync, readFileSync, rmSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {join, resolve} from 'node:path'
import {hostedPart} from './retention-erasure-hosted.ts'
import {executable, judged, message, onPath, run, undecided, type Part, type Verdict} from './retention-erasure-lib.ts'
import {erasedPart, sweptPart} from './retention-erasure-local.ts'

type Page = {path: string; section: string | null; needs: [string, RegExp][]}

const ROOT = resolve(import.meta.dirname, '..', '..')
const PAGES: Page[] = [
  {
    path: 'apps/site/content/docs/data-flow.mdx',
    section: null,
    needs: [
      [
        'what erasure cannot reach: git, every clone and the hosted copy',
        /(?=.*eras)(?=.*cannot reach)(?=.*committed to git)(?=.*every clone)(?=.*(server|hosted))(?=.*copy)/i,
      ],
      [
        'a checkout that exists and never has another session keeps its records',
        /checkout that exists and never has another session keeps its records/i,
      ],
    ],
  },
  {
    path: 'deploy/README.md',
    section: 'Backups',
    needs: [
      [
        'backups of the database and the bucket hold an erased person until they expire',
        /(?=.*database)(?=.*bucket)(?=.*holds an erased person until it expires)/i,
      ],
      ['backups are to expire within 30 days', /expire within 30 days/i],
      ['erase is run again after a restore', /(?=.*after a restore)(?=.*run `erase` again)/i],
    ],
  },
]
const NOT_COVERED = [
  'the published privacy policy (a human act)',
  'that a real backup expires: only what the documents tell the operator is read',
  'object storage other than the in-memory stand-in the script serves',
  'a database other than a fresh PostgreSQL the script starts',
  'events of a checkout that exists and never has another session',
]
const THRESHOLDS = {
  a: 'records older than the retention gone after session-start, younger ones byte for byte, a waiting or deferred prompt kept 90 days and then reported without its text; the same after a worktree or a repository was removed, with no preview of a due prompt left in the main checkout; a prompt of a removed folder outside git or without .napl, and of a directory without a readable record that was quiet for 90 days, gone at its day and not before',
  b: '0 canaries under the data root after the documented deletion, the other workspace and the committed .napl unchanged',
  c: '0 columns holding the name, audit rows equal but for one tombstone, every credential 401, the second person and the mirrored objects unchanged',
  d: 'the pages say what erasure cannot reach and what backups hold',
}

function missing(page: Page, source: string): string[] {
  const scope =
    page.section === null
      ? source.split(/\n\s*\n/)
      : source.split(/^## /m).filter((part) => part.startsWith(`${page.section}\n`))
  const blocks = scope.map((block) => block.replaceAll(/\s+/g, ' '))
  return page.needs
    .filter(([, pattern]) => !blocks.some((block) => pattern.test(block)))
    .map(([what]) => `${page.path} does not say: ${what}`)
}

function without(page: Page, source: string): string {
  if (page.section !== null) return source.split(`## ${page.section}\n`)[0] ?? ''
  return source
    .split(/\n\s*\n/)
    .filter((block) => !page.needs.some(([, pattern]) => pattern.test(block.replaceAll(/\s+/g, ' '))))
    .join('\n\n')
}

function documentsPart(): Part {
  try {
    const sources = PAGES.map((page) => ({page, source: readFileSync(join(ROOT, page.path), 'utf8')}))
    const misses = sources.flatMap(({page, source}) => missing(page, source))
    const needed = PAGES.reduce((sum, page) => sum + page.needs.length, 0)
    const flagged = sources.flatMap(({page, source}) => missing(page, without(page, source))).length
    const measured = {
      pages: PAGES.map((page) => page.path),
      statementsLookedFor: needed,
      statementsFound: needed - misses.length,
      control: {fault: 'the same pages with those passages cut out', reported: flagged === needed, misses: flagged},
    }
    if (flagged !== needed) return undecided('vacuous-run: control not reported: the pages without the text', measured)
    return judged(misses, measured)
  } catch (error) {
    return undecided(`infra: ${message(error).slice(0, 300)}`)
  }
}

async function revision(): Promise<string | null> {
  const given = process.env['NAPL_REV'] ?? ''
  if (/^[0-9a-f]{7,40}$/.test(given)) return given
  const head = await run('git', ['rev-parse', 'HEAD'], {
    cwd: ROOT,
    env: {PATH: process.env['PATH'] ?? '/usr/bin:/bin'},
  })
  return head.code === 0 ? head.stdout.trim() : null
}

async function main(): Promise<void> {
  const bin = process.env['NAPL_BIN'] ?? ''
  const api = process.env['NAPL_SYNC_API_BIN'] ?? ''
  const napl = bin === '' ? '' : resolve(bin)
  const scratch = mkdtempSync(join(tmpdir(), 'napl-v41-'))
  const absent = !executable(napl) ? 'sut-absent' : onPath('git') === null ? 'tool-absent:git' : null
  const local = (part: (scratch: string, bin: string) => Promise<Part>) =>
    absent === null ? part(scratch, napl) : Promise.resolve(undecided(absent, {needs: 'NAPL_BIN'}))
  try {
    const [a, b, c] = await Promise.all([
      local(sweptPart),
      local(erasedPart),
      hostedPart(scratch, api === '' ? '' : resolve(api)),
    ])
    const parts: [string, Part][] = [
      ['a', a],
      ['b', b],
      ['c', c],
      ['d', documentsPart()],
    ]
    const failed = parts.filter(([, part]) => part.verdict === 'fail')
    const open = parts.filter(([, part]) => part.verdict === 'cannot-decide')
    const status: Verdict = failed.length > 0 ? 'fail' : open.length > 0 ? 'cannot-decide' : 'pass'
    const misses = failed.flatMap(([letter, part]) => part.misses.map((miss) => `(${letter}) ${miss}`))
    const undecidedReasons = [...new Set(open.map(([, part]) => part.reason ?? 'infra'))]
    const reason =
      status === 'pass'
        ? null
        : status === 'fail'
          ? `${misses.length} misses: ${misses.slice(0, 5).join('; ')}`
          : undecidedReasons.join('; ')
    const metrics = {
      ...Object.fromEntries(
        parts.map(([letter, part]) => [
          letter,
          {
            verdict: part.verdict,
            ...(part.reason === undefined ? {} : {reason: part.reason}),
            ...(part.misses.length === 0 ? {} : {misses: part.misses}),
            ...part.measured,
          },
        ]),
      ),
      notCovered: NOT_COVERED,
    }
    for (const miss of misses) process.stdout.write(`${miss}\n`)
    const sut = {bin: napl === '' ? null : napl, rev: await revision()}
    process.stdout.write(
      `${JSON.stringify({v: 1, rig: 'V-41', status, reason, metrics, thresholds: THRESHOLDS, sut, seed: null})}\n`,
    )
    process.exitCode = status === 'pass' ? 0 : status === 'fail' ? 1 : 3
  } finally {
    rmSync(scratch, {recursive: true, force: true})
  }
}

await main()
