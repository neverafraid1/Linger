import { lazy, Suspense, useEffect, useMemo, useRef, useState } from 'react'
import { useSearchParams } from 'react-router-dom'
import { Globe, Layers, RefreshCw, Sparkles, WandSparkles } from 'lucide-react'
import { api, type ExternalList, type VirtualLibrary } from '../api'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { PageHeader } from '../components/ui/primitives'
import { cn } from '../lib/utils'
import CoverDialogs, { type CoverDialogState } from '../components/CoverDialogs'
import { useCachedList } from '../lib/useCachedList'
import { usePendingIds } from '../lib/usePendingIds'
import { invalidateAllCurationCaches } from '../lib/viewCache'
import type { ExternalListAdoptTarget } from './externalListLogic'
import SmartRuleList from './smart-curation/SmartRuleList'
import ExternalListPanel from './smart-curation/ExternalListPanel'
import type { SmartRuleModalState, ExternalListModalState } from './smart-curation/types'

const SmartRuleModal = lazy(() => import('./smart-curation/SmartRuleModal'))
const ExternalListModal = lazy(() => import('../components/ExternalListModal'))

const SMART_CURATION_RULES_CACHE_KEY = 'page:smart-curation:rules'
const EXTERNAL_LISTS_CACHE_KEY = 'page:external-lists'
const LIBRARIES_CACHE_KEY = 'page:libraries'

type SmartCurationTab = 'rules' | 'external_lists'

async function fetchRules() {
  const { Items } = await api.getVirtualLibraries()
  return Items.filter(item => item.Config?.Mode !== 'external_list')
}

export default function SmartCurationPage() {
  const { toast, confirmDelete } = useFeedback()
  const [searchParams, setSearchParams] = useSearchParams()

  // Keep both lists mounted so switching tabs never restarts a load.
  const rules = useCachedList(SMART_CURATION_RULES_CACHE_KEY, { fetchList: fetchRules }, {
    silentRefresh: true, errorMessage: '条件规则加载失败',
  })
  const externalLists = useCachedList(EXTERNAL_LISTS_CACHE_KEY, { fetchPage: api.getExternalLists }, {
    silentRefresh: true, errorMessage: '外部榜单加载失败',
  })
  const { items: libraries, load: loadPhysicalLibraries } = useCachedList(LIBRARIES_CACHE_KEY, {
    fetchPage: api.getLibraries,
  })
  const syncingRules = usePendingIds()
  const syncingLists = usePendingIds()
  const [coverDialog, setCoverDialog] = useState<CoverDialogState>(null)
  const adoptSeqRef = useRef(0)
  const unmountedRef = useRef(false)

  const [activeTab, setActiveTab] = useState<SmartCurationTab>(() =>
    searchParams.get('tab') === 'external_lists' ? 'external_lists' : 'rules',
  )

  const [ruleModal, setRuleModal] = useState<SmartRuleModalState | null>(null)
  const [externalListModal, setExternalListModal] = useState<ExternalListModalState | null>(null)

  const physicalLibraries = useMemo(
    () => libraries.filter(lib => !lib.IsVirtual && lib.CollectionType?.toLowerCase() !== 'boxsets'),
    [libraries],
  )
  const physicalNameById = useMemo(
    () => Object.fromEntries(physicalLibraries.map(lib => [lib.Id, lib.Name])),
    [physicalLibraries],
  )

  useEffect(() => {
    unmountedRef.current = false
    return () => {
      unmountedRef.current = true
      adoptSeqRef.current++
    }
  }, [])

  useEffect(() => {
    const tabParam = searchParams.get('tab')
    const createParam = searchParams.get('create')
    const adoptParam = searchParams.get('adopt')?.trim() || ''
    const modeParam = searchParams.get('mode')

    if (adoptParam) {
      const adoptMode = modeParam === 'external_list' ? 'external_list' : 'rule'
      const nextTab: SmartCurationTab = adoptMode === 'external_list' ? 'external_lists' : 'rules'
      setActiveTab(nextTab)

      const next = new URLSearchParams(searchParams)
      next.delete('adopt')
      next.delete('mode')
      next.delete('create')
      if (nextTab === 'external_lists') {
        next.set('tab', 'external_lists')
      } else {
        next.delete('tab')
      }
      setSearchParams(next, { replace: true })

      const seq = ++adoptSeqRef.current
      void api.getItem(adoptParam, 'Overview,ProviderIds')
        .then(item => {
          if (unmountedRef.current || seq !== adoptSeqRef.current) return
          const target: ExternalListAdoptTarget = {
            id: item.Id || adoptParam,
            name: item.Name || '',
            overview: item.Overview ?? '',
          }
          if (adoptMode === 'external_list') {
            setExternalListModal({ mode: 'create', adoptTarget: target })
          } else {
            setRuleModal({
              mode: 'create',
              initialOutputMode: 'collection',
              adoptTarget: target,
            })
          }
        })
        .catch(err => {
          if (unmountedRef.current || seq !== adoptSeqRef.current) return
          toast.exception(err, '读取待接管合集信息失败')
        })
      return
    }

    if (tabParam === 'external_lists') {
      setActiveTab('external_lists')
    } else if (tabParam === 'rules') {
      setActiveTab('rules')
    }

    if (createParam === 'collection' || createParam === 'virtual_library') {
      adoptSeqRef.current++
      setActiveTab('rules')
      setRuleModal({
        mode: 'create',
        initialOutputMode: createParam === 'collection' ? 'collection' : 'virtual_library',
      })
      const next = new URLSearchParams(searchParams)
      next.delete('create')
      if (next.get('tab') === 'external_lists') {
        next.delete('tab')
      }
      setSearchParams(next, { replace: true })
    }
  }, [searchParams, setSearchParams, toast])

  function openRuleModal(next: SmartRuleModalState) {
    adoptSeqRef.current++
    setRuleModal(next)
  }

  function openExternalListModal(next: ExternalListModalState) {
    adoptSeqRef.current++
    setExternalListModal(next)
  }

  function handleSwitchTab(nextTab: SmartCurationTab) {
    adoptSeqRef.current++
    setActiveTab(nextTab)
    const next = new URLSearchParams(searchParams)
    if (nextTab === 'external_lists') {
      next.set('tab', 'external_lists')
    } else {
      next.delete('tab')
    }
    next.delete('create')
    setSearchParams(next, { replace: true })
  }

  function openCover(key: string, name: string) {
    adoptSeqRef.current++
    setCoverDialog({ mode: 'single', key, name })
  }

  function refreshRules() {
    invalidateAllCurationCaches()
    void rules.load()
    void loadPhysicalLibraries()
  }

  function refreshLists() {
    invalidateAllCurationCaches()
    void externalLists.load()
    void loadPhysicalLibraries()
  }

  async function handleSyncSmartCollection(item: VirtualLibrary) {
    if (!syncingRules.begin(item.Id)) return
    try {
      const res = await api.syncSmartCollection(item.Id)
      invalidateAllCurationCaches()
      if (unmountedRef.current) return
      rules.updateItems(current => current.map(entry => entry.Id === item.Id ? res.Item : entry))
      toast.success(`「${item.Name}」成员已同步（共 ${res.SyncedItems} 项）`)
    } catch (err) {
      toast.exception(err, '同步智能合集失败')
      void rules.load()
    } finally {
      syncingRules.finish(item.Id)
    }
  }

  function handleDeleteRule(item: VirtualLibrary) {
    const isCollection = item.OutputMode === 'collection'
    return confirmDelete({
      title: isCollection
        ? `删除智能合集「${item.Name}」`
        : `删除虚拟媒体库「${item.Name}」`,
      description: isCollection
        ? '将删除该智能合集规则及关联的 BoxSet 合集，不会删除任何物理媒体文件。'
        : '仅删除该虚拟媒体库与规则配置，不影响任何物理媒体库与磁盘文件。',
      remove: () => api.deleteVirtualLibrary(item.Id),
      onSuccess: () => {
        refreshRules()
        toast.success(isCollection ? '已删除智能合集' : '已删除虚拟媒体库')
      },
    })
  }

  async function handleSyncExternalList(list: ExternalList) {
    if (!syncingLists.begin(list.Id)) return
    try {
      const res = await api.syncExternalList(list.Id)
      invalidateAllCurationCaches()
      if (unmountedRef.current) return
      externalLists.updateItems(current => current.map(item => item.Id === list.Id ? res.List : item))
      const progress = `「${list.Name}」同步完成：已入库 ${res.MatchedEntries} / ${res.TotalEntries} 条`
      toast.success(res.SyncedCollectionItems == null
        ? progress
        : `${progress}，合集更新 ${res.SyncedCollectionItems} 条`)
      void loadPhysicalLibraries()
    } catch (err) {
      toast.exception(err, '同步外部榜单失败')
      void externalLists.load()
    } finally {
      syncingLists.finish(list.Id)
    }
  }

  function handleDeleteExternalList(list: ExternalList) {
    const targetDesc =
      list.OutputMode === 'collection'
        ? '将同时删除关联的智能合集，不会删除磁盘上的任何媒体文件。'
        : '将同时删除关联的虚拟媒体库，不会删除磁盘上的任何媒体文件。'
    return confirmDelete({
      title: `删除外部榜单「${list.Name}」`,
      description: targetDesc,
      remove: () => api.deleteExternalList(list.Id, true),
      onSuccess: () => {
        refreshLists()
        toast.success('已删除外部榜单')
      },
    })
  }

  const activeList = activeTab === 'rules' ? rules : externalLists

  return (
    <div>
      <PageHeader
        title="智能编排"
        count={activeList.items.length}
        actions={
          <>
            <Button
              key="action-refresh"
              variant="secondary"
              onClick={() => void activeList.load({ silent: false })}
              disabled={activeList.loading}
            >
              <RefreshCw className={cn('h-4 w-4', activeList.loading && 'animate-spin')} />
              刷新
            </Button>
            <Button
              key="action-batch-covers"
              variant="secondary"
              onClick={() => {
                adoptSeqRef.current++
                setCoverDialog({ mode: 'batch' })
              }}
            >
              <WandSparkles className="h-4 w-4" />
              批量生成封面
            </Button>
            {activeTab === 'rules' && (
              <Button
                key="action-create-smart-collection"
                variant="secondary"
                onClick={() => openRuleModal({ mode: 'create', initialOutputMode: 'collection' })}
              >
                <Layers className="h-4 w-4" />
                新建智能合集
              </Button>
            )}
            {activeTab === 'rules' && (
              <Button
                key="action-create-virtual-library"
                variant="primary"
                onClick={() => openRuleModal({ mode: 'create', initialOutputMode: 'virtual_library' })}
              >
                <Sparkles className="h-4 w-4" />
                新建虚拟库
              </Button>
            )}
            {activeTab === 'external_lists' && (
              <Button
                key="action-create-external-list"
                variant="primary"
                onClick={() => openExternalListModal({ mode: 'create' })}
              >
                <Globe className="h-4 w-4" />
                新建外部榜单
              </Button>
            )}
          </>
        }
      />

      <div className="mb-5 inline-flex flex-wrap items-center gap-1 rounded-xl border border-line bg-subtle/60 p-1">
        <button
          type="button"
          onClick={() => handleSwitchTab('rules')}
          className={cn(
            'inline-flex h-8 items-center gap-1.5 rounded-lg px-3 text-[13px] font-medium transition-colors',
            activeTab === 'rules'
              ? 'bg-surface text-ink shadow-2xs font-semibold'
              : 'text-ink-muted hover:text-ink',
          )}
        >
          <Sparkles className="h-3.5 w-3.5" />
          <span>条件规则（虚拟库 / 智能合集） ({rules.items.length})</span>
        </button>
        <button
          type="button"
          onClick={() => handleSwitchTab('external_lists')}
          className={cn(
            'inline-flex h-8 items-center gap-1.5 rounded-lg px-3 text-[13px] font-medium transition-colors',
            activeTab === 'external_lists'
              ? 'bg-surface text-ink shadow-2xs font-semibold'
              : 'text-ink-muted hover:text-ink',
          )}
        >
          <Globe className="h-3.5 w-3.5" />
          <span>外部榜单（MDBList / TMDB / Trakt） ({externalLists.items.length})</span>
        </button>
      </div>

      {activeTab === 'rules' ? (
        <SmartRuleList
          data={rules}
          physicalNameById={physicalNameById}
          pendingIds={syncingRules.pendingIds}
          onEdit={openRuleModal}
          onSync={handleSyncSmartCollection}
          onDelete={handleDeleteRule}
          onDesignCover={openCover}
        />
      ) : (
        <ExternalListPanel
          data={externalLists}
          physicalNameById={physicalNameById}
          pendingIds={syncingLists.pendingIds}
          onEdit={openExternalListModal}
          onSync={handleSyncExternalList}
          onDelete={handleDeleteExternalList}
          onDesignCover={openCover}
        />
      )}

      <Suspense fallback={null}>
        {ruleModal && (
          <SmartRuleModal
            key={
              ruleModal.mode === 'edit'
                ? `${ruleModal.rule.OutputMode}:${ruleModal.rule.Id}`
                : `create:${ruleModal.initialOutputMode}:${ruleModal.adoptTarget?.id ?? 'new'}`
            }
            rule={ruleModal.mode === 'edit' ? ruleModal.rule : undefined}
            adoptTarget={ruleModal.mode === 'create' ? ruleModal.adoptTarget : undefined}
            initialOutputMode={ruleModal.mode === 'create' ? ruleModal.initialOutputMode : undefined}
            physicalLibraries={physicalLibraries}
            onClose={() => setRuleModal(null)}
            onSaved={refreshRules}
          />
        )}

        {externalListModal && (
          <ExternalListModal
            key={
              externalListModal.mode === 'edit'
                ? externalListModal.list.Id
                : `create:${externalListModal.adoptTarget?.id ?? 'new'}`
            }
            list={externalListModal.mode === 'edit' ? externalListModal.list : undefined}
            adoptTarget={externalListModal.mode === 'create' ? externalListModal.adoptTarget : undefined}
            physicalLibraries={physicalLibraries}
            onClose={() => setExternalListModal(null)}
            onSaved={refreshLists}
          />
        )}
      </Suspense>
      <CoverDialogs
        dialog={coverDialog}
        onChange={setCoverDialog}
        onSaved={invalidateAllCurationCaches}
        onGenerated={() => {
          refreshRules()
          void externalLists.load()
        }}
      />
    </div>
  )
}
