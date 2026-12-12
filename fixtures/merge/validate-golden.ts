import {createHash} from 'node:crypto'
import {readdirSync, readFileSync} from 'node:fs'
import {join} from 'node:path'

type Generated = Record<string, string>

type ModuleState = {source: string; generated?: Generated}

type Modules = Record<string, ModuleState>

type Side = {modules: Modules}

type Conflict =
  | {
      module: string
      level: 'sentence'
      atomIndex: number
      subIndex: number
      base: string | null
      ours: string | null
      theirs: string | null
    }
  | {module: string; level: 'atom'; atomIndex: number; base: string | null; ours: string | null; theirs: string | null}
  | {
      module: string
      level: 'frontmatter-scalar'
      atomIndex: number
      field: string
      base: string | null
      ours: string | null
      theirs: string | null
    }
  | {module: string; level: 'generated'; base: Generated | null; ours: Generated | null; theirs: Generated | null}

type Outcome =
  | {outcome: 'merged'; parents: 'ours+theirs'; modules: Modules}
  | {outcome: 'conflict'; conflicts: Conflict[]; merged: {modules: Modules}}

type Atom = {
  text: string
  region: 'frontmatter' | 'body'
  kind: 'fence' | 'field' | 'heading' | 'prose' | 'code' | 'blank'
  key: string | null
}

type Op = {kind: 'keep'} | {kind: 'replace'; text: string} | {kind: 'delete'}

type Aligned = {ops: Op[]; inserts: string[][]}

type Piece = {kind: 'text'; text: string} | {kind: 'conflict'; conflict: Conflict}

type CaseFile = {
  id: string
  category: string
  title: string
  rule: string
  ruleText: string
  alsoRules: string[]
  base: Side
  ours: Side
  theirs: Side
  expected: unknown
}

const RULES: Record<string, string> = {
  '8.2.1': 'Take the lowest common ancestor in the snapshot DAG.',
  '8.2.2': 'If only one side changed the module, take that side. If both changed it identically, take it once.',
  '8.2.3.a': 'Disjoint atom changes apply together.',
  '8.2.3.b': 'If the same atom changed on both sides, align sentences. Disjoint sentence changes apply together.',
  '8.2.3.c': 'If the same sentence changed differently, that is a conflict.',
  '8.2.3.d':
    'Inserts at the same position are ordered by content hash, so the result does not depend on which side is "ours".',
  '8.2.4':
    'List fields (`deps`, `covers`, `satisfies`) take a set union of additions and removals. A scalar changed on both sides is a conflict.',
  '8.2.5':
    'If both sides changed the same `generated` module, that is a module-level conflict, because code is never text-merged.',
}

const CATEGORIES: Record<string, string[]> = {
  'disjoint-atoms': ['8.2.2', '8.2.3.a'],
  'same-atom-disjoint-sentences': ['8.2.3.b'],
  'same-sentence': ['8.2.3.c'],
  'simultaneous-inserts': ['8.2.3.d'],
  'frontmatter-union': ['8.2.4'],
  'generated-module': ['8.2.5', '8.2.2'],
}

const LIST_FIELDS = ['deps', 'covers', 'satisfies']

const ABBREVIATIONS = ['etc', 'vs', 'cf', 'al', 'Mr', 'Mrs', 'Ms', 'Dr', 'St', 'Fig', 'No']

const CASE_NAME = /^(\d{2})-[a-z0-9]+(-[a-z0-9]+)*\.json$/

const CASE_ID = /^G-(\d{2})$/

const MODULE_PATH = /^crates\/[a-z0-9_]+\/[a-z0-9_]+\.napl$/

const EXPECTED_CASES = 40

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === 'string')
}

function isGenerated(value: unknown): value is Generated {
  return isRecord(value) && Object.values(value).every((item) => typeof item === 'string')
}

function canonical(value: unknown): string {
  if (Array.isArray(value)) {
    return `[${value.map(canonical).join(',')}]`
  }
  if (isRecord(value)) {
    return `{${Object.keys(value)
      .toSorted()
      .map((key) => `${JSON.stringify(key)}:${canonical(value[key])}`)
      .join(',')}}`
  }
  return JSON.stringify(value)
}

function sha256(text: string): string {
  return createHash('sha256').update(text, 'utf8').digest('hex')
}

function splitLines(source: string): string[] {
  const lines: string[] = []
  let start = 0
  for (let index = 0; index < source.length; index += 1) {
    if (source[index] === '\n') {
      lines.push(source.slice(start, index + 1))
      start = index + 1
    }
  }
  if (start < source.length) {
    lines.push(source.slice(start))
  }
  return lines
}

function contentOf(line: string): string {
  return line.endsWith('\n') ? line.slice(0, -1) : line
}

function isBlank(content: string): boolean {
  return /^[ \t]*$/.test(content)
}

function isFence(content: string): boolean {
  return /^[ \t]*```/.test(content)
}

function isHeading(content: string): boolean {
  return content.startsWith('#')
}

function isListItem(content: string): boolean {
  return /^[ \t]*([-*+]|[0-9]+[.)]) /.test(content)
}

function fieldKey(content: string): string | null {
  const match = /^([A-Za-z0-9_][A-Za-z0-9_-]*):/.exec(content)
  return match === null ? null : (match[1] ?? null)
}

function atomsOf(source: string): Atom[] {
  const lines = splitLines(source)
  if (lines.length === 0 || contentOf(lines[0] ?? '') !== '---') {
    throw new Error('the module source has no frontmatter')
  }
  let close = -1
  for (let index = 1; index < lines.length; index += 1) {
    if (contentOf(lines[index] ?? '') === '---') {
      close = index
      break
    }
  }
  if (close < 0) {
    throw new Error('the module source has no closing frontmatter fence')
  }
  const atoms: Atom[] = []
  for (let index = 0; index <= close; index += 1) {
    const line = lines[index] ?? ''
    const key = index > 0 && index < close ? fieldKey(contentOf(line)) : null
    const startsAtom = index === 0 || index === close || key !== null
    if (startsAtom) {
      atoms.push({text: line, region: 'frontmatter', kind: key === null ? 'fence' : 'field', key})
    } else {
      const last = atoms[atoms.length - 1]
      if (last === undefined) {
        throw new Error('frontmatter continuation without an atom')
      }
      last.text += line
    }
  }
  let inFence = false
  let previous = 'none'
  for (let index = close + 1; index < lines.length; index += 1) {
    const line = lines[index] ?? ''
    const content = contentOf(line)
    let startsAtom = false
    if (previous === 'none') {
      startsAtom = true
    } else if (inFence) {
      startsAtom = false
    } else {
      startsAtom =
        isFence(content) ||
        isHeading(content) ||
        isListItem(content) ||
        (!isBlank(content) && (previous === 'blank' || previous === 'heading' || previous === 'fence-close'))
    }
    if (startsAtom) {
      let kind: Atom['kind'] = 'prose'
      if (isFence(content)) {
        kind = 'code'
      } else if (isHeading(content)) {
        kind = 'heading'
      } else if (isBlank(content)) {
        kind = 'blank'
      }
      atoms.push({text: line, region: 'body', kind, key: null})
    } else {
      const last = atoms[atoms.length - 1]
      if (last === undefined) {
        throw new Error('body continuation without an atom')
      }
      last.text += line
    }
    if (inFence) {
      if (isFence(content)) {
        inFence = false
        previous = 'fence-close'
      } else {
        previous = 'fence-content'
      }
    } else if (isFence(content)) {
      inFence = true
      previous = 'fence-open'
    } else if (isBlank(content)) {
      previous = 'blank'
    } else if (isHeading(content)) {
      previous = 'heading'
    } else if (isListItem(content)) {
      previous = 'list'
    } else {
      previous = 'plain'
    }
  }
  return atoms
}

function sentencesOf(text: string): string[] {
  const spans: string[] = []
  let start = 0
  let index = 0
  while (index < text.length) {
    const char = text[index]
    if (char === '.' || char === '!' || char === '?') {
      let look = index + 1
      while (look < text.length && /[ \t\n\r]/.test(text[look] ?? '')) {
        look += 1
      }
      const opener = text[look] ?? ''
      if (look > index + 1 && /[A-Z0-9]/.test(opener)) {
        spans.push(text.slice(start, look))
        start = look
        index = look
        continue
      }
    }
    index += 1
  }
  spans.push(text.slice(start))
  return spans
}

function align(base: string[], side: string[]): Aligned {
  const rows = base.length + 1
  const cols = side.length + 1
  const table: number[][] = Array.from({length: rows}, () => Array.from({length: cols}, () => 0))
  for (let i = base.length - 1; i >= 0; i -= 1) {
    for (let j = side.length - 1; j >= 0; j -= 1) {
      const down = table[i + 1]?.[j] ?? 0
      const right = table[i]?.[j + 1] ?? 0
      const diagonal = table[i + 1]?.[j + 1] ?? 0
      const row = table[i]
      if (row !== undefined) {
        row[j] = base[i] === side[j] ? diagonal + 1 : Math.max(down, right)
      }
    }
  }
  const matches: Array<[number, number]> = []
  let i = 0
  let j = 0
  while (i < base.length && j < side.length) {
    if (base[i] === side[j]) {
      matches.push([i, j])
      i += 1
      j += 1
    } else if ((table[i + 1]?.[j] ?? 0) >= (table[i]?.[j + 1] ?? 0)) {
      i += 1
    } else {
      j += 1
    }
  }
  matches.push([base.length, side.length])
  const ops: Op[] = base.map(() => ({kind: 'keep'}))
  const inserts: string[][] = Array.from({length: base.length + 1}, () => [])
  let baseCursor = 0
  let sideCursor = 0
  for (const [matchBase, matchSide] of matches) {
    const baseGap = matchBase - baseCursor
    const sideGap = matchSide - sideCursor
    if (baseGap > 0 && sideGap > 0 && baseGap !== sideGap) {
      throw new Error('ambiguous alignment: a gap pairs unequal runs')
    }
    for (let offset = 0; offset < baseGap; offset += 1) {
      const sideText = side[sideCursor + offset]
      ops[baseCursor + offset] =
        sideGap > 0 && sideText !== undefined ? {kind: 'replace', text: sideText} : {kind: 'delete'}
    }
    if (baseGap === 0) {
      for (let offset = 0; offset < sideGap; offset += 1) {
        inserts[matchBase]?.push(side[sideCursor + offset] ?? '')
      }
    }
    baseCursor = matchBase + 1
    sideCursor = matchSide + 1
  }
  return {ops, inserts}
}

function mergeInserts(ours: string[], theirs: string[]): string[] {
  if ((ours.length > 1 && theirs.length > 0) || (theirs.length > 1 && ours.length > 0)) {
    throw new Error('several inserts from one side at a position the other side also inserts at')
  }
  const union = ours.concat(theirs.filter((text) => !ours.includes(text)))
  if (ours.length > 0 && theirs.length > 0) {
    return union.toSorted((left, right) => (sha256(left) < sha256(right) ? -1 : 1))
  }
  return union
}

type Descend = (index: number, base: string, ours: string | null, theirs: string | null) => Piece[]

function mergeSequence(base: string[], ours: string[], theirs: string[], descend: Descend): Piece[] {
  const alignedOurs = align(base, ours)
  const alignedTheirs = align(base, theirs)
  const out: Piece[] = []
  for (let index = 0; index <= base.length; index += 1) {
    for (const text of mergeInserts(alignedOurs.inserts[index] ?? [], alignedTheirs.inserts[index] ?? [])) {
      out.push({kind: 'text', text})
    }
    const baseText = base[index]
    if (baseText === undefined) {
      break
    }
    const o = alignedOurs.ops[index] ?? {kind: 'keep'}
    const t = alignedTheirs.ops[index] ?? {kind: 'keep'}
    if (o.kind === 'keep' && t.kind === 'keep') {
      out.push({kind: 'text', text: baseText})
    } else if (o.kind === 'keep' && t.kind === 'replace') {
      out.push({kind: 'text', text: t.text})
    } else if (o.kind === 'replace' && t.kind === 'keep') {
      out.push({kind: 'text', text: o.text})
    } else if (o.kind === 'replace' && t.kind === 'replace') {
      if (o.text === t.text) {
        out.push({kind: 'text', text: o.text})
      } else {
        out.push(...descend(index, baseText, o.text, t.text))
      }
    } else if (o.kind === 'delete' && t.kind === 'delete') {
      continue
    } else if (o.kind === 'delete' && t.kind === 'keep') {
      continue
    } else if (o.kind === 'keep' && t.kind === 'delete') {
      continue
    } else {
      out.push(...descend(index, baseText, o.kind === 'replace' ? o.text : null, t.kind === 'replace' ? t.text : null))
    }
  }
  return out
}

function parseList(value: string): string[] | null {
  const match = /^\[(.*)\]$/.exec(value.trim())
  if (match === null) {
    return null
  }
  const inner = (match[1] ?? '').trim()
  return inner === '' ? [] : inner.split(',').map((item) => item.trim())
}

function fieldValue(atom: Atom): string {
  const key = atom.key ?? ''
  return atom.text.slice(key.length + 1).trim()
}

function mergeFrontmatter(module: string, base: Atom[], ours: Atom[], theirs: Atom[]): Piece[] {
  if (base.length !== ours.length || base.length !== theirs.length) {
    throw new Error('frontmatter field sets differ between sides')
  }
  const out: Piece[] = []
  base.forEach((atom, index) => {
    const o = ours[index]
    const t = theirs[index]
    if (o === undefined || t === undefined || o.key !== atom.key || t.key !== atom.key) {
      throw new Error('frontmatter field order differs between sides')
    }
    if (atom.key === null) {
      out.push({kind: 'text', text: atom.text})
    } else if (o.text === t.text) {
      out.push({kind: 'text', text: o.text})
    } else if (o.text === atom.text) {
      out.push({kind: 'text', text: t.text})
    } else if (t.text === atom.text) {
      out.push({kind: 'text', text: o.text})
    } else if (LIST_FIELDS.includes(atom.key)) {
      const b = parseList(fieldValue(atom))
      const ol = parseList(fieldValue(o))
      const tl = parseList(fieldValue(t))
      if (b === null || ol === null || tl === null) {
        throw new Error(`list field ${atom.key} is not an inline list`)
      }
      const removed = new Set([...b.filter((item) => !ol.includes(item)), ...b.filter((item) => !tl.includes(item))])
      const added = [...ol.filter((item) => !b.includes(item)), ...tl.filter((item) => !b.includes(item))]
      const merged = [...new Set([...b.filter((item) => !removed.has(item)), ...added])].toSorted()
      out.push({kind: 'text', text: `${atom.key}: [${merged.join(', ')}]\n`})
    } else {
      out.push({
        kind: 'conflict',
        conflict: {
          module,
          level: 'frontmatter-scalar',
          atomIndex: index,
          field: atom.key,
          base: fieldValue(atom),
          ours: fieldValue(o),
          theirs: fieldValue(t),
        },
      })
    }
  })
  return out
}

function mergeBody(module: string, offset: number, base: Atom[], ours: Atom[], theirs: Atom[]): Piece[] {
  const texts = (atoms: Atom[]): string[] => atoms.map((atom) => atom.text)
  for (const atoms of [base, ours, theirs]) {
    if (new Set(texts(atoms)).size !== atoms.length) {
      throw new Error('duplicate atom text inside one module')
    }
  }
  const descend: Descend = (index, baseText, oursText, theirsText) => {
    const atomIndex = offset + index
    const baseAtom = base[index]
    if (oursText === null || theirsText === null || baseAtom === undefined || baseAtom.kind !== 'prose') {
      return [
        {
          kind: 'conflict',
          conflict: {module, level: 'atom', atomIndex, base: baseText, ours: oursText, theirs: theirsText},
        },
      ]
    }
    const baseSentences = sentencesOf(baseText)
    const sentenceDescend: Descend = (subIndex, sentenceBase, sentenceOurs, sentenceTheirs) => [
      {
        kind: 'conflict',
        conflict: {
          module,
          level: 'sentence',
          atomIndex,
          subIndex,
          base: sentenceBase,
          ours: sentenceOurs,
          theirs: sentenceTheirs,
        },
      },
    ]
    if (new Set(baseSentences).size !== baseSentences.length) {
      throw new Error('duplicate sentence text inside one atom')
    }
    return mergeSequence(baseSentences, sentencesOf(oursText), sentencesOf(theirsText), sentenceDescend)
  }
  return mergeSequence(texts(base), texts(ours), texts(theirs), descend)
}

function sameGenerated(left: Generated | undefined, right: Generated | undefined): boolean {
  return canonical(left ?? null) === canonical(right ?? null)
}

function sameState(left: ModuleState | undefined, right: ModuleState | undefined): boolean {
  if (left === undefined || right === undefined) {
    return left === right
  }
  return left.source === right.source && sameGenerated(left.generated, right.generated)
}

function joinPieces(pieces: Piece[]): string | null {
  let text = ''
  for (const piece of pieces) {
    if (piece.kind === 'conflict') {
      return null
    }
    text += piece.text
  }
  return text
}

function conflictsOf(pieces: Piece[]): Conflict[] {
  return pieces.flatMap((piece) => (piece.kind === 'conflict' ? [piece.conflict] : []))
}

function mergeModule(
  path: string,
  base: ModuleState | undefined,
  ours: ModuleState | undefined,
  theirs: ModuleState | undefined,
): {state: ModuleState | null; conflicts: Conflict[]} {
  if (sameState(ours, theirs) || sameState(theirs, base)) {
    return {state: ours ?? null, conflicts: []}
  }
  if (sameState(ours, base)) {
    return {state: theirs ?? null, conflicts: []}
  }
  if (base === undefined || ours === undefined || theirs === undefined) {
    throw new Error(`module ${path} is added on both sides with different content`)
  }
  const oursRegenerated = !sameGenerated(ours.generated, base.generated)
  const theirsRegenerated = !sameGenerated(theirs.generated, base.generated)
  if (oursRegenerated !== theirsRegenerated) {
    throw new Error(
      `module ${path}: one side regenerated and the other side changed the module: 01 section 8.2 item 5 is silent`,
    )
  }
  if (oursRegenerated && sameGenerated(ours.generated, theirs.generated)) {
    throw new Error(
      `module ${path}: both sides regenerated identical code from different prose: 01 section 8.2 item 5 is silent`,
    )
  }
  let source: string | null
  let proseConflicts: Conflict[] = []
  if (ours.source === theirs.source) {
    source = ours.source
  } else if (ours.source === base.source) {
    source = theirs.source
  } else if (theirs.source === base.source) {
    source = ours.source
  } else {
    const baseAtoms = atomsOf(base.source)
    const oursAtoms = atomsOf(ours.source)
    const theirsAtoms = atomsOf(theirs.source)
    const part = (atoms: Atom[], region: Atom['region']): Atom[] => atoms.filter((atom) => atom.region === region)
    const frontmatter = mergeFrontmatter(
      path,
      part(baseAtoms, 'frontmatter'),
      part(oursAtoms, 'frontmatter'),
      part(theirsAtoms, 'frontmatter'),
    )
    const body = mergeBody(
      path,
      part(baseAtoms, 'frontmatter').length,
      part(baseAtoms, 'body'),
      part(oursAtoms, 'body'),
      part(theirsAtoms, 'body'),
    )
    const pieces = [...frontmatter, ...body]
    proseConflicts = conflictsOf(pieces)
    source = joinPieces(pieces)
  }
  const conflicts = [...proseConflicts]
  if (oursRegenerated) {
    conflicts.push({
      module: path,
      level: 'generated',
      base: base.generated ?? null,
      ours: ours.generated ?? null,
      theirs: theirs.generated ?? null,
    })
  }
  if (source === null) {
    return {state: null, conflicts}
  }
  const state: ModuleState = {source}
  if (!oursRegenerated && base.generated !== undefined) {
    state.generated = base.generated
  }
  return {state, conflicts}
}

function mergeSides(base: Side, ours: Side, theirs: Side): Outcome {
  const paths = [
    ...new Set([...Object.keys(base.modules), ...Object.keys(ours.modules), ...Object.keys(theirs.modules)]),
  ].toSorted()
  const modules: Modules = {}
  const conflicts: Conflict[] = []
  for (const path of paths) {
    const merged = mergeModule(path, base.modules[path], ours.modules[path], theirs.modules[path])
    conflicts.push(...merged.conflicts)
    if (merged.state !== null) {
      modules[path] = merged.state
    }
  }
  if (conflicts.length === 0) {
    return {outcome: 'merged', parents: 'ours+theirs', modules}
  }
  return {outcome: 'conflict', conflicts, merged: {modules}}
}

function swapConflict(conflict: Conflict): Conflict {
  switch (conflict.level) {
    case 'sentence':
      return {...conflict, ours: conflict.theirs, theirs: conflict.ours}
    case 'atom':
      return {...conflict, ours: conflict.theirs, theirs: conflict.ours}
    case 'frontmatter-scalar':
      return {...conflict, ours: conflict.theirs, theirs: conflict.ours}
    case 'generated':
      return {...conflict, ours: conflict.theirs, theirs: conflict.ours}
  }
}

function swapOutcome(outcome: Outcome): Outcome {
  if (outcome.outcome === 'merged') {
    return outcome
  }
  return {...outcome, conflicts: outcome.conflicts.map(swapConflict)}
}

function parseModules(value: unknown, label: string, errors: string[]): Modules {
  const modules: Modules = {}
  if (!isRecord(value)) {
    errors.push(`${label}: modules must be an object`)
    return modules
  }
  for (const [path, state] of Object.entries(value)) {
    if (!MODULE_PATH.test(path)) {
      errors.push(`${label}: module path ${path} does not match ${MODULE_PATH.source}`)
    }
    if (!isRecord(state) || typeof state.source !== 'string') {
      errors.push(`${label}: module ${path} needs a string source`)
      continue
    }
    const extra = Object.keys(state).filter((key) => key !== 'source' && key !== 'generated')
    if (extra.length > 0) {
      errors.push(`${label}: module ${path} has unknown keys ${extra.join(', ')}`)
    }
    if (state.generated !== undefined && !isGenerated(state.generated)) {
      errors.push(`${label}: module ${path} generated must map paths to strings`)
      continue
    }
    modules[path] =
      state.generated === undefined ? {source: state.source} : {source: state.source, generated: state.generated}
  }
  return modules
}

function parseSide(value: unknown, label: string, errors: string[]): Side {
  if (!isRecord(value) || Object.keys(value).join() !== 'modules') {
    errors.push(`${label}: a side is exactly {modules}`)
    return {modules: {}}
  }
  return {modules: parseModules(value.modules, label, errors)}
}

function checkSubset(label: string, modules: Modules, errors: string[]): void {
  for (const [path, state] of Object.entries(modules)) {
    const source = state.source
    if (!source.endsWith('\n') || source.includes('\r') || source.includes('\t') || source.includes('`')) {
      errors.push(`${label}: ${path} must end in a newline and hold no CR, tab or backtick`)
    }
    for (let index = 0; index < source.length; index += 1) {
      const char = source[index]
      if (char !== '.' && char !== '!' && char !== '?') {
        continue
      }
      const before = source[index - 1] ?? ''
      const after = source[index + 1] ?? ''
      if (char === '.' && /[A-Za-z0-9]/.test(before) && /[A-Za-z0-9]/.test(after)) {
        errors.push(`${label}: ${path} has a protected dot at offset ${index}`)
      }
      const word = /([A-Za-z]+)$/.exec(source.slice(0, index))
      if (char === '.' && word !== null && ABBREVIATIONS.includes(word[1] ?? '')) {
        errors.push(`${label}: ${path} has an abbreviation dot at offset ${index}`)
      }
    }
  }
}

function parseCase(name: string, value: unknown): {file: CaseFile | null; errors: string[]} {
  const errors: string[] = []
  const keys = ['id', 'category', 'title', 'rule', 'ruleText', 'alsoRules', 'base', 'ours', 'theirs', 'expected']
  if (!isRecord(value)) {
    return {file: null, errors: ['the case is not a JSON object']}
  }
  const missing = keys.filter((key) => !Object.hasOwn(value, key))
  const extra = Object.keys(value).filter((key) => !keys.includes(key))
  errors.push(...missing.map((key) => `missing key ${key}`), ...extra.map((key) => `unknown key ${key}`))
  const nameMatch = CASE_NAME.exec(name)
  const idMatch = typeof value.id === 'string' ? CASE_ID.exec(value.id) : null
  if (nameMatch === null) {
    errors.push(`file name ${name} does not match ${CASE_NAME.source}`)
  }
  if (idMatch === null) {
    errors.push('id must match G-NN')
  } else if (nameMatch !== null && nameMatch[1] !== idMatch[1]) {
    errors.push(`id ${String(value.id)} does not match the file number ${nameMatch[1]}`)
  }
  if (typeof value.category !== 'string' || !Object.hasOwn(CATEGORIES, value.category)) {
    errors.push('category must be one of the six S-04 categories')
  }
  if (typeof value.title !== 'string' || value.title.trim() === '') {
    errors.push('title must be a non-empty string')
  }
  const alsoRules = isStringArray(value.alsoRules) ? value.alsoRules : []
  if (!isStringArray(value.alsoRules)) {
    errors.push('alsoRules must be an array of rule ids')
  }
  const rule = typeof value.rule === 'string' ? value.rule : ''
  if (!Object.hasOwn(RULES, rule)) {
    errors.push(`rule ${rule} is not a 01 section 8.2 rule id`)
  } else if (value.ruleText !== RULES[rule]) {
    errors.push(`ruleText for ${rule} is not the 01 section 8.2 text`)
  }
  for (const also of alsoRules) {
    if (!Object.hasOwn(RULES, also) || also === rule) {
      errors.push(`alsoRules entry ${also} is not a distinct rule id`)
    }
  }
  const allowed = typeof value.category === 'string' ? CATEGORIES[value.category] : undefined
  if (allowed !== undefined && !allowed.includes(rule)) {
    errors.push(`rule ${rule} is not a primary rule of category ${String(value.category)}`)
  }
  const base = parseSide(value.base, 'base', errors)
  const ours = parseSide(value.ours, 'ours', errors)
  const theirs = parseSide(value.theirs, 'theirs', errors)
  const sides: Array<[string, Side]> = [
    ['base', base],
    ['ours', ours],
    ['theirs', theirs],
  ]
  for (const [label, side] of sides) {
    checkSubset(label, side.modules, errors)
  }
  if (errors.length > 0) {
    return {file: null, errors}
  }
  return {
    file: {
      id: String(value.id),
      category: String(value.category),
      title: String(value.title),
      rule,
      ruleText: String(value.ruleText),
      alsoRules,
      base,
      ours,
      theirs,
      expected: value.expected,
    },
    errors,
  }
}

function checkCase(file: CaseFile): string[] {
  const errors: string[] = []
  try {
    const derived = mergeSides(file.base, file.ours, file.theirs)
    if (canonical(derived) !== canonical(file.expected)) {
      errors.push(`expected differs from the 01 section 8.2 derivation: ${canonical(derived)}`)
    }
    const swapped = mergeSides(file.base, file.theirs, file.ours)
    if (canonical(swapOutcome(swapped)) !== canonical(derived)) {
      errors.push('merge(base, theirs, ours) is not the ours/theirs exchange of merge(base, ours, theirs)')
    }
    const idempotent = mergeSides(file.base, file.ours, file.ours)
    if (canonical(idempotent) !== canonical({outcome: 'merged', parents: 'ours+theirs', modules: file.ours.modules})) {
      errors.push('merge(base, ours, ours) is not ours')
    }
  } catch (error) {
    errors.push(error instanceof Error ? error.message : 'unexpected failure')
  }
  return errors
}

function main(): number {
  const directory = process.argv[2]
  if (directory === undefined) {
    process.stderr.write('usage: validate-golden.ts <golden directory>\n')
    return 2
  }
  const names = readdirSync(directory).toSorted()
  let valid = 0
  const ids = new Set<string>()
  const perCategory: Record<string, number> = {}
  for (const name of names) {
    let errors: string[] = []
    let rule = '-'
    try {
      const parsedJson: unknown = JSON.parse(readFileSync(join(directory, name), 'utf8'))
      const parsed = parseCase(name, parsedJson)
      errors = parsed.errors
      if (parsed.file !== null) {
        rule = parsed.file.rule
        if (ids.has(parsed.file.id)) {
          errors.push(`duplicate id ${parsed.file.id}`)
        }
        ids.add(parsed.file.id)
        perCategory[parsed.file.category] = (perCategory[parsed.file.category] ?? 0) + 1
        errors.push(...checkCase(parsed.file))
      }
    } catch (error) {
      errors.push(error instanceof Error ? error.message : 'unreadable case file')
    }
    if (errors.length === 0) {
      valid += 1
      process.stdout.write(`case ${name} ok rule=${rule}\n`)
    } else {
      process.stdout.write(`case ${name} INVALID rule=${rule}\n`)
      for (const message of errors) {
        process.stdout.write(`  ${message}\n`)
      }
    }
  }
  const missingCategories = Object.keys(CATEGORIES).filter((category) => (perCategory[category] ?? 0) < 6)
  for (const category of missingCategories) {
    process.stdout.write(`category ${category} has fewer than 6 cases\n`)
  }
  process.stdout.write(`golden: ${names.length} cases, ${valid} valid, ${names.length - valid} invalid\n`)
  const complete = names.length === EXPECTED_CASES && valid === EXPECTED_CASES && missingCategories.length === 0
  return complete ? 0 : 1
}

process.exitCode = main()
