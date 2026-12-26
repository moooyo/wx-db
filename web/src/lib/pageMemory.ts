/**
 * Lightweight in-memory state & scroll position store so switching top-level pages
 * restores the user's exact scroll offset and active filters without jumping.
 */

const scrollMap = new Map<string, number>();
const stateMap = new Map<string, unknown>();

export function saveScroll(key: string, top: number): void {
  scrollMap.set(key, top);
}

export function getSavedScroll(key: string): number {
  return scrollMap.get(key) ?? 0;
}

export function savePageState<T>(key: string, value: T): void {
  stateMap.set(key, value);
}

export function getPageState<T>(key: string): T | undefined {
  return stateMap.get(key) as T | undefined;
}
