import { lazy, Suspense } from 'react'
import { api } from '../api'

const CoverGeneratorModal = lazy(() => import('./cover-generator/CoverGeneratorModal'))
const BatchCoverGeneratorModal = lazy(() => import('./cover-generator/BatchCoverGeneratorModal'))

export type CoverDialogState =
  | { mode: 'batch' }
  | { mode: 'single'; key: string; name?: string }
  | null

interface CoverDialogsProps {
  dialog: CoverDialogState
  onChange: (dialog: CoverDialogState) => void
  onSaved?: () => void
  onGenerated: () => void
}

export default function CoverDialogs({ dialog, onChange, onSaved, onGenerated }: CoverDialogsProps) {
  if (!dialog) return null
  const common = { apiAdapter: api.coverGenerator, onClose: () => onChange(null), onSaved }
  return (
    <Suspense fallback={null}>
      {dialog.mode === 'single' ? (
        <CoverGeneratorModal
          {...common}
          key={dialog.key}
          targetKey={dialog.key}
          targetName={dialog.name}
          onApplied={onGenerated}
        />
      ) : (
        <BatchCoverGeneratorModal
          {...common}
          onCompleted={onGenerated}
          onCustomizeTarget={key => onChange({ mode: 'single', key })}
        />
      )}
    </Suspense>
  )
}
