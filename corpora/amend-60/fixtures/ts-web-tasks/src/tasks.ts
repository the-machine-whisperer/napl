export type Task = {
  id: number
  title: string
  done: boolean
  createdAt: string
}

export type TaskStore = {
  tasks: Task[]
  nextId: number
}

export type TaskFilter = 'all' | 'open' | 'done'

export type Result<T> = {ok: true; value: T} | {ok: false; error: string}

export const createStore = (): TaskStore => ({tasks: [], nextId: 1})

export const addTask = (store: TaskStore, title: string, now: Date): Result<Task> => {
  const trimmed = title.trim()
  if (trimmed.length === 0) {
    return {ok: false, error: 'title-required'}
  }
  const task: Task = {id: store.nextId, title: trimmed, done: false, createdAt: now.toISOString()}
  store.tasks.push(task)
  store.nextId += 1
  return {ok: true, value: task}
}

export const setDone = (store: TaskStore, id: number, done: boolean): Result<Task> => {
  const task = store.tasks.find((candidate) => candidate.id === id)
  if (!task) {
    return {ok: false, error: 'not-found'}
  }
  task.done = done
  return {ok: true, value: task}
}

export const removeTask = (store: TaskStore, id: number): Result<Task> => {
  const index = store.tasks.findIndex((candidate) => candidate.id === id)
  if (index === -1) {
    return {ok: false, error: 'not-found'}
  }
  const [removed] = store.tasks.splice(index, 1)
  return {ok: true, value: removed}
}

export const listTasks = (store: TaskStore, filter: TaskFilter): Task[] => {
  if (filter === 'open') {
    return store.tasks.filter((task) => !task.done)
  }
  if (filter === 'done') {
    return store.tasks.filter((task) => task.done)
  }
  return [...store.tasks]
}

export const parseFilter = (value: string | null): TaskFilter | null => {
  if (value === null || value === 'all') {
    return 'all'
  }
  if (value === 'open' || value === 'done') {
    return value
  }
  return null
}
