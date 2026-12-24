// Keep at most one trailing refresh, including when several events arrive during a slow GET.
export function createSingleFlightPoller(read: (surfaceError: boolean) => Promise<void>, delay = 5000) {
  let timer: ReturnType<typeof setTimeout> | undefined
  let running = false
  let queued: boolean | undefined
  let polling = false
  let active = false

  function schedule() {
    clearTimeout(timer)
    if (active && polling && !running) timer = setTimeout(refresh, delay)
  }

  function refresh(surfaceError = false) {
    if (!active) return
    if (running) {
      queued = surfaceError || queued === true
      return
    }
    clearTimeout(timer)
    running = true
    void read(surfaceError).finally(() => {
      running = false
      const next = queued
      queued = undefined
      if (next !== undefined) refresh(next)
      else schedule()
    })
  }

  return {
    refresh,
    start() {
      active = true
      refresh(true)
    },
    setPolling(enabled: boolean) {
      polling = enabled
      schedule()
    },
    stop() {
      active = false
      queued = undefined
      clearTimeout(timer)
    },
  }
}
