import type { CoverGeneratorApiAdapter } from '../../api'
import { useState, type RefObject, type Dispatch, type SetStateAction } from 'react'
import { validateFontFile, type CoverFontInfo, type CoverGeneratorConfigResponse } from '../../pages/coverGeneratorLogic'
import { useFeedback } from '../Feedback'

interface FontActions {
  apiAdapter: CoverGeneratorApiAdapter
  mountedRef: RefObject<boolean>
  setConfig: Dispatch<SetStateAction<CoverGeneratorConfigResponse | null>>
  onUploaded: (font: CoverFontInfo) => void
  onDeleted: (id: string, config: CoverGeneratorConfigResponse) => void
}

export function useCoverFonts({ apiAdapter, mountedRef, setConfig, onUploaded, onDeleted }: FontActions) {
  const { toast, confirm } = useFeedback()
  const [uploadingFont, setUploadingFont] = useState(false)
  const [deletingFontId, setDeletingFontId] = useState<string | null>(null)
  const [fontError, setFontError] = useState('')

  async function handleUploadFont(file: File) {
    const validation = validateFontFile(file)
    if (!validation.ok) {
      setFontError(validation.error)
      return
    }
    setFontError('')
    setUploadingFont(true)
    try {
      const uploaded = await apiAdapter.uploadFont(file)
      if (!mountedRef.current) return
      setConfig(current =>
        current
          ? {
              ...current,
              Fonts: [...current.Fonts.filter(item => item.Id !== uploaded.Id), uploaded],
            }
          : current,
      )
      onUploaded(uploaded)
      toast.success(`已上传自定义字体「${uploaded.Name}」`)
    } catch (err) {
      if (!mountedRef.current) return
      setFontError(err instanceof Error ? err.message : '字体上传失败')
    } finally {
      if (mountedRef.current) {
        setUploadingFont(false)
      }
    }
  }

  async function handleDeleteFont(font: CoverFontInfo) {
    const ok = await confirm({
      title: `删除自定义字体「${font.Name}」`,
      description: '删除后，正在使用该字体的配置将自动回退到默认字体。',
      confirmLabel: '删除字体',
      danger: true,
    })
    if (!ok || !mountedRef.current) return

    setFontError('')
    setDeletingFontId(font.Id)
    try {
      await apiAdapter.deleteFont(font.Id)
      const refreshed = await apiAdapter.getConfig()
      if (!mountedRef.current) return
      setConfig(refreshed)
      onDeleted(font.Id, refreshed)
      toast.success(`已删除自定义字体「${font.Name}」`)
    } catch (err) {
      if (!mountedRef.current) return
      setFontError(err instanceof Error ? err.message : '删除字体失败')
    } finally {
      if (mountedRef.current) {
        setDeletingFontId(null)
      }
    }
  }

  return {
    uploading: uploadingFont,
    deletingFontId,
    uploadError: fontError,
    onUploadFont: handleUploadFont,
    onDeleteFont: handleDeleteFont,
  }
}
