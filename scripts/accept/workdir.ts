import {existsSync, lstatSync, mkdirSync, rmSync, writeFileSync} from 'node:fs'
import {join} from 'node:path'
import {Undecided} from './rig.ts'
import {scrubFiles} from './secrets.ts'

const MARK = '.napl-rig-work'

export function freshWork(out: string): string {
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
