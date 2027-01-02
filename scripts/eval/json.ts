export type Json = null | boolean | number | string | Json[] | JsonObject
export type JsonObject = {[key: string]: Json}

export const isObject = (value: unknown): value is JsonObject =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

export const field = (value: Json | undefined, key: string): Json | undefined =>
  isObject(value) ? value[key] : undefined

export const text = (value: Json | undefined): string => (typeof value === 'string' ? value : '')

export const list = (value: Json | undefined): Json[] => (Array.isArray(value) ? value : [])

export const parseJson = (line: string): Json => {
  try {
    const value: Json = JSON.parse(line)
    return value
  } catch {
    return null
  }
}
