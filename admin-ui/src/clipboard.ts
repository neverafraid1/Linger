/**
 * Copies text in both secure contexts and HTTP-hosted admin pages.
 *
 * The asynchronous Clipboard API is normally restricted to HTTPS/localhost.
 * The temporary textarea fallback keeps copy buttons usable when an
 * administrator opens Linlang through a LAN IP over plain HTTP.
 */
export async function copyText(text: string): Promise<void> {
  // Do not await an API that is known to be unavailable on an HTTP LAN
  // origin: doing so may consume the click's user activation before the
  // synchronous fallback runs.
  if (window.isSecureContext && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text)
      return
    } catch {
      // Permission and secure-context failures can still use the legacy path.
    }
  }

  const textarea = document.createElement('textarea')
  const activeElement = document.activeElement instanceof HTMLElement ? document.activeElement : null
  const selection = window.getSelection()
  const previousRange = selection && selection.rangeCount > 0 ? selection.getRangeAt(0).cloneRange() : null

  textarea.value = text
  textarea.readOnly = true
  textarea.setAttribute('aria-hidden', 'true')
  Object.assign(textarea.style, {
    position: 'fixed',
    top: '0',
    left: '-9999px',
    width: '1px',
    height: '1px',
    opacity: '0',
    fontSize: '16px',
    pointerEvents: 'none',
  })
  document.body.appendChild(textarea)

  let copied = false
  try {
    textarea.focus({ preventScroll: true })
    textarea.select()
    textarea.setSelectionRange(0, text.length)
    copied = document.execCommand('copy')
  } finally {
    textarea.remove()
    if (selection) {
      selection.removeAllRanges()
      if (previousRange) selection.addRange(previousRange)
    }
    activeElement?.focus({ preventScroll: true })
  }

  if (!copied) throw new Error('浏览器拒绝访问剪贴板')
}
