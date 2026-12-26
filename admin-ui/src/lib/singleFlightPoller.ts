// Keep at most one trailing refresh, including when several events arrive during a slow GET.
export function createSingleFlightPoller(read: (surfaceError: boolean) => Promise<void>, delay = 5000) {
  let timer: ReturnType<typeof setTimeout> | undefined
  let running = false
  let queued: boolean | undefined
  let polling = false
  let active = false
  let listening = false

  function isDocumentHidden() {
    return typeof document !== 'undefined' && document.visibilityState === 'hidden'
  }

  function schedule() {
    clearTimeout(timer)
    timer = undefined
    if (active && polling && !running && !isDocumentHidden()) {
      timer = setTimeout(() => refresh(false), delay)
    }
  }

  function onVisibilityChange() {
    if (!active) return
    if (isDocumentHidden()) {
      clearTimeout(timer)
      timer = undefined
    } else if (polling) {
      refresh(false)
    }
  }

  function attachVisibilityListener() {
    if (
      listening ||
      typeof document === 'undefined' ||
      typeof document.addEventListener !== 'function'
    ) {
      return
    }
    document.addEventListener('visibilitychange', onVisibilityChange)
    listening = true
  }

  function detachVisibilityListener() {
    if (
      !listening ||
      typeof document === 'undefined' ||
      typeof document.removeEventListener !== 'function'
    ) {
      return
    }
    document.removeEventListener('visibilitychange', onVisibilityChange)
    listening = false
  }

  function refresh(surfaceError = false) {
    if (!active) return
    if (running) {
      queued = surfaceError || queued === true
      return
    }
    clearTimeout(timer)
    timer = undefined
    running = true
    void read(surfaceError).finally(() => {
      running = false
      const next = queued
      queued = undefined
      // Visibility will trigger the next automatic poll. Always honor explicit refreshes.
      const waitForVisibility = next === false && polling && isDocumentHidden()
      if (next !== undefined && !waitForVisibility) refresh(next)
      else schedule()
    })
  }

  return {
    refresh,
    start() {
      active = true
      attachVisibilityListener()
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
      timer = undefined
      detachVisibilityListener()
    },
  }
}
