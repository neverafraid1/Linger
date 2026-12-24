export function closeSocket(ws: WebSocket) {
  if (ws.readyState === WebSocket.CONNECTING) {
    ws.onopen = () => ws.close()
    ws.onmessage = null
    ws.onerror = null
    ws.onclose = null
  } else {
    ws.close()
  }
}
