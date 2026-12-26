import type { ExternalList, VirtualLibrary, VirtualOutputMode } from '../../api'
import type { useCachedList } from '../../lib/useCachedList'
import type { ExternalListAdoptTarget } from '../externalListLogic'

export type SmartRuleModalState =
  | { mode: 'create'; initialOutputMode: VirtualOutputMode; adoptTarget?: ExternalListAdoptTarget }
  | { mode: 'edit'; rule: VirtualLibrary }

export type ExternalListModalState =
  | { mode: 'create'; adoptTarget?: ExternalListAdoptTarget }
  | { mode: 'edit'; list: ExternalList }

export interface CurationPanelProps<T, Modal> {
  data: ReturnType<typeof useCachedList<T>>
  physicalNameById: Record<string, string>
  pendingIds: ReadonlySet<string>
  onEdit: (state: Modal) => void
  onSync: (item: T) => void
  onDelete: (item: T) => void
  onDesignCover: (key: string, name: string) => void
}
