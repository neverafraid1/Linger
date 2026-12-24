import type { UpdateCloudDriveConfigPayload } from '../api'

export function withTokenDraft(current: UpdateCloudDriveConfigPayload, token: string): UpdateCloudDriveConfigPayload {
  const { ApiToken, ClearApiToken, ...rest } = current
  return token.trim() === '' ? rest : { ...rest, ApiToken: token }
}
