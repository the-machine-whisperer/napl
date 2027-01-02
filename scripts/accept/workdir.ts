import {existsSync, lstatSync, mkdirSync, mkdtempSync, rmSync, writeFileSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {dirname, join, resolve} from 'node:path'
import {Undecided} from './rig.ts'
import {scrubFiles} from './secrets.ts'

const MARK = '.napl-rig-work'

function inWorkspace(path: string): boolean {
  const dir = resolve(path)
  return existsSync(join(dir, '.napl')) || (dirname(dir) !== dir && inWorkspace(dirname(dir)))
}

function outsideWork(): string {
  if (inWorkspace(tmpdir())) {
    throw new Undecided('work-in-workspace', `${tmpdir()} lies in a napl workspace, which the rig would change`)
  }
  const work = mkdtempSync(join(tmpdir(), 'napl-rig-'))
  process.once('exit', () => rmSync(work, {recursive: true, force: true}))
  return work
}

export function freshWork(out: string): string {
  if (inWorkspace(out)) return outsideWork()
  const work = join(out, 'work')
  const held = lstatSync(work, {throwIfNoEntry: false})
  if (held && !(held.isDirectory() && existsSync(join(work, MARK)))) {
    throw new Undecided('work-not-ours', `${work} has no ${MARK} mark: the rig removes only a work directory it made`)
  }
  rmSync(work, {recursive: true, force: true})
  mkdirSync(work, {recursive: true})
  writeFileSync(join(work, MARK), '')
  process.once('exit', () => scrubFiles(work))
  return work
}
