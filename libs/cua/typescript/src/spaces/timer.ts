/** The longest wait a timer can hold; `setTimeout` runs a longer one at once. */
const MAX_TIMER_MS = 2 ** 31 - 1

/** `ms` (it may be `Infinity`) as a `setTimeout` delay. */
export const timerDelay = (ms: number): number => Math.min(ms, MAX_TIMER_MS)
