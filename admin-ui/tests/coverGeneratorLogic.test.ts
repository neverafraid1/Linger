import test from 'node:test'
import assert from 'node:assert/strict'
import {
  buildPreviewPayload,
  buildTargetConfigPatch,
  countEligibleBatchTargets,
  coverDefaults,
  coverDefaultsChanged,
  COVER_COLOR_PRESETS,
  COVER_FONT_SCALES,
  COVER_SELECTION_MODES,
  COVER_TEMPLATES,
  createCoverDraft,
  defaultAspectRatioForKind,
  DISCRETE_PREVIEW_DEBOUNCE_MS,
  formatBatchResultSummary,
  formatFontOptionLabel,
  formatTargetBadge,
  getChineseFontOptions,
  getEnglishFontOptions,
  groupCoverTargets,
  MAX_FONT_FILE_BYTES,
  normalizeHexColor,
  resolveCoverPreviewDebounceMs,
  TYPING_PREVIEW_DEBOUNCE_MS,
  validateFontFile,
  validateHexColor,
  type CoverFontInfo,
  type CoverGeneratorConfigResponse,
  type CoverTargetConfigDto,
  type CoverTargetSummaryDto,
} from '../src/pages/coverGeneratorLogic.js'

function makeTargetConfig(overrides: Partial<CoverTargetConfigDto> = {}): CoverTargetConfigDto {
  return {
    Template: null,
    AspectRatio: null,
    Title: null,
    Subtitle: null,
    Font: null,
    EnglishFont: null,
    FontScale: null,
    SelectionMode: null,
    ColorMode: null,
    BgColor: null,
    PinnedItemIds: [],
    ExcludedItemIds: [],
    LastGeneratedTag: null,
    LastGeneratedAt: null,
    Excluded: false,
    ...overrides,
  }
}

function makeTarget(overrides: Partial<CoverTargetSummaryDto> = {}): CoverTargetSummaryDto {
  const kind = overrides.Kind ?? 'library'
  return {
    TargetKey: kind === 'collection' ? 'collection:45' : 'library:12',
    Kind: kind,
    Id: kind === 'collection' ? '45' : '12',
    Name: kind === 'collection' ? '漫威合集' : '华语电影',
    CollectionType: kind === 'collection' ? null : 'movies',
    IsVirtual: false,
    DefaultAspectRatio: kind === 'collection' ? 'portrait_2x3' : 'landscape_16x9',
    DefaultSubtitle: kind === 'collection' ? 'COLLECTION' : 'MOVIES',
    HasPrimaryImage: false,
    IsGeneratedCover: false,
    HasManualCover: false,
    CurrentImageTag: null,
    Config: makeTargetConfig(),
    ...overrides,
  }
}

function makeGlobalConfig(
  overrides: Partial<CoverGeneratorConfigResponse> = {},
): CoverGeneratorConfigResponse {
  return {
    DefaultTemplate: 'diagonal_collage',
    DefaultFont: 'smiley_sans',
    DefaultEnglishFont: 'montserrat_bold',
    DefaultFontScale: 'standard',
    DefaultSelectionMode: 'top_rated',
    DefaultColorMode: 'auto_palette',
    DefaultBgColor: '#182235',
    DefaultOutputFormat: 'jpeg',
    RespectManualCovers: true,
    ExcludedTargetKeys: [],
    Fonts: [
      {
        Id: 'smiley_sans',
        Name: '得意黑',
        IsCustom: false,
        IsLatinOnly: false,
        Available: true,
        FileName: null,
      },
      {
        Id: 'lxgw_wenkai',
        Name: '霞鹜文楷',
        IsCustom: false,
        IsLatinOnly: false,
        Available: true,
        FileName: null,
      },
      {
        Id: 'source_han_serif',
        Name: '思源宋体',
        IsCustom: false,
        IsLatinOnly: false,
        Available: true,
        FileName: null,
      },
      {
        Id: 'montserrat_bold',
        Name: 'Montserrat Bold',
        IsCustom: false,
        IsLatinOnly: true,
        Available: true,
        FileName: null,
      },
      {
        Id: 'custom_brand',
        Name: '自定义黑体',
        IsCustom: true,
        IsLatinOnly: false,
        Available: true,
        FileName: 'brand.otf',
      },
    ],
    Targets: [],
    ...overrides,
  }
}

test('metadata constants expose all 4 templates, 3 font scales, 3 selection modes, and 6 color presets', () => {
  assert.deepEqual(
    COVER_TEMPLATES.map(item => [item.id, item.name]),
    [
      ['diagonal_collage', '流光斜拼'],
      ['layered_fan', '立体叠扇'],
      ['hero_backdrop', '巨幕焦点'],
      ['grid_collage', '精选画廊'],
    ],
  )

  assert.deepEqual(
    COVER_FONT_SCALES.map(item => [item.value, item.label]),
    [
      ['compact', '紧凑'],
      ['standard', '标准醒目'],
      ['large', '超大巨幕'],
    ],
  )

  assert.deepEqual(
    COVER_SELECTION_MODES.map(item => [item.value, item.label]),
    [
      ['top_rated', '高分优先'],
      ['recently_added', '最新入库'],
      ['random', '随机精选'],
    ],
  )

  assert.deepEqual(
    COVER_COLOR_PRESETS.map(item => [item.name, item.hex]),
    [
      ['电影深蓝', '#182235'],
      ['暗夜绯红', '#2b1420'],
      ['翡翠深绿', '#122925'],
      ['暖金琥珀', '#2d2113'],
      ['紫罗兰暮', '#221733'],
      ['高级炭灰', '#1d2026'],
    ],
  )
})

test('createCoverDraft applies 16:9 library defaults, 2:3 collection defaults, and per-target overrides', () => {
  const globalConfig = makeGlobalConfig({
    DefaultTemplate: 'layered_fan',
    DefaultFont: 'lxgw_wenkai',
    DefaultEnglishFont: 'montserrat_bold',
    DefaultFontScale: 'large',
    DefaultSelectionMode: 'recently_added',
    DefaultColorMode: 'custom',
    DefaultBgColor: '#2B1420',
    DefaultOutputFormat: 'webp',
    ExcludedTargetKeys: ['collection:45'],
  })

  const libraryTarget = makeTarget({
    TargetKey: 'library:12',
    Kind: 'library',
    Name: '科幻电影',
    DefaultAspectRatio: 'landscape_16x9',
    DefaultSubtitle: 'SCI-FI MOVIES',
  })
  const libDraft = createCoverDraft(libraryTarget, globalConfig)
  assert.equal(libDraft.aspectRatio, 'landscape_16x9')
  assert.equal(libDraft.template, 'layered_fan')
  assert.equal(libDraft.title, '')
  assert.equal(libDraft.subtitle, '')
  assert.equal(libDraft.font, 'lxgw_wenkai')
  assert.equal(libDraft.englishFont, 'montserrat_bold')
  assert.equal(libDraft.fontScale, 'large')
  assert.equal(libDraft.selectionMode, 'recently_added')
  assert.equal(libDraft.colorMode, 'custom')
  assert.equal(libDraft.bgColor, '#2b1420')
  assert.equal(libDraft.outputFormat, 'webp')
  assert.equal(libDraft.excluded, false)

  const collectionTarget = makeTarget({
    TargetKey: 'collection:45',
    Kind: 'collection',
    Name: '宫崎骏动画',
    DefaultAspectRatio: 'portrait_2x3',
    DefaultSubtitle: 'COLLECTION',
  })
  const colDraft = createCoverDraft(collectionTarget, globalConfig)
  assert.equal(colDraft.aspectRatio, 'portrait_2x3')
  assert.equal(colDraft.title, '')
  assert.equal(colDraft.subtitle, '')
  assert.equal(colDraft.excluded, true)

  const overriddenTarget = makeTarget({
    TargetKey: 'library:99',
    Kind: 'library',
    Name: '纪录片',
    DefaultAspectRatio: 'landscape_16x9',
    DefaultSubtitle: 'DOCUMENTARY',
    Config: makeTargetConfig({
      Template: 'hero_backdrop',
      AspectRatio: 'portrait_2x3',
      Title: '人文纪录',
      Subtitle: 'DOCU SERIES',
      Font: 'source_han_serif',
      EnglishFont: 'custom_brand',
      FontScale: 'compact',
      SelectionMode: 'random',
      ColorMode: 'auto_palette',
      BgColor: '#122925',
      PinnedItemIds: ['101', ' 202 ', '101', ''],
      ExcludedItemIds: ['303', '303'],
      Excluded: true,
    }),
  })
  const overriddenDraft = createCoverDraft(overriddenTarget, globalConfig)
  assert.equal(overriddenDraft.template, 'hero_backdrop')
  assert.equal(overriddenDraft.aspectRatio, 'portrait_2x3')
  assert.equal(overriddenDraft.title, '人文纪录')
  assert.equal(overriddenDraft.subtitle, 'DOCU SERIES')
  assert.equal(overriddenDraft.font, 'source_han_serif')
  assert.equal(overriddenDraft.englishFont, 'custom_brand')
  assert.equal(overriddenDraft.fontScale, 'compact')
  assert.equal(overriddenDraft.selectionMode, 'random')
  assert.equal(overriddenDraft.colorMode, 'auto_palette')
  assert.equal(overriddenDraft.bgColor, '#122925')
  assert.deepEqual(overriddenDraft.pinnedItemIds, ['101', '202'])
  assert.deepEqual(overriddenDraft.excludedItemIds, ['303'])
  assert.equal(overriddenDraft.excluded, true)

  assert.equal(defaultAspectRatioForKind('library'), 'landscape_16x9')
  assert.equal(defaultAspectRatioForKind('collection'), 'portrait_2x3')
})

test('buildPreviewPayload and buildTargetConfigPatch preserve null inheritance and serialize explicit overrides cleanly', () => {
  const globalConfig = makeGlobalConfig()
  const baseTarget = makeTarget()
  const baseDraft = createCoverDraft(baseTarget, globalConfig)

  const autoPayload = buildPreviewPayload(
    {
      ...baseDraft,
      title: '  华语精选  ',
      subtitle: '   ',
      colorMode: 'auto_palette',
      bgColor: '#2b1420',
      pinnedItemIds: ['10', '20', '10'],
      excludedItemIds: [],
    },
    7,
  )
  assert.deepEqual(autoPayload, {
    TargetKey: 'library:12',
    Template: 'diagonal_collage',
    AspectRatio: 'landscape_16x9',
    Title: '华语精选',
    Subtitle: '',
    Font: 'smiley_sans',
    EnglishFont: 'montserrat_bold',
    FontScale: 'standard',
    SelectionMode: 'top_rated',
    ColorMode: 'auto_palette',
    OutputFormat: 'jpeg',
    PinnedItemIds: ['10', '20'],
    ExcludedItemIds: [],
    RandomSeed: 7,
  })
  assert.equal('BgColor' in autoPayload, false)

  const customPayload = buildPreviewPayload(
    {
      ...baseDraft,
      colorMode: 'custom',
      bgColor: '#ABC',
      subtitle: '  CINEMA  ',
      outputFormat: 'webp',
    },
    0,
  )
  assert.equal(customPayload.BgColor, '#aabbcc')
  assert.equal(customPayload.Subtitle, 'CINEMA')
  assert.equal(customPayload.OutputFormat, 'webp')
  assert.equal(customPayload.RandomSeed, 0)

  // Toggling Excluded alone must NOT lock null-inherited fields into hardcoded overrides.
  const excludedOnlyPatch = buildTargetConfigPatch(
    {
      ...baseDraft,
      excluded: true,
    },
    baseTarget,
    globalConfig,
  )
  assert.deepEqual(excludedOnlyPatch, {
    Template: null,
    AspectRatio: null,
    Title: null,
    Subtitle: null,
    Font: null,
    EnglishFont: null,
    FontScale: null,
    SelectionMode: null,
    ColorMode: null,
    BgColor: null,
    PinnedItemIds: [],
    ExcludedItemIds: [],
    Excluded: true,
  })

  // Global custom color mode also stays null-inherited unless colorMode/bgColor is edited.
  const customGlobal = makeGlobalConfig({
    DefaultColorMode: 'custom',
    DefaultBgColor: '#2B1420',
  })
  const customGlobalDraft = createCoverDraft(baseTarget, customGlobal)
  assert.deepEqual(
    buildTargetConfigPatch({ ...customGlobalDraft, excluded: true }, baseTarget, customGlobal),
    {
      Template: null,
      AspectRatio: null,
      Title: null,
      Subtitle: null,
      Font: null,
      EnglishFont: null,
      FontScale: null,
      SelectionMode: null,
      ColorMode: null,
      BgColor: null,
      PinnedItemIds: [],
      ExcludedItemIds: [],
      Excluded: true,
    },
  )
  const changedCustomBgPatch = buildTargetConfigPatch(
    { ...customGlobalDraft, bgColor: '#122925' },
    baseTarget,
    customGlobal,
  )
  assert.equal(changedCustomBgPatch.ColorMode, 'custom')
  assert.equal(changedCustomBgPatch.BgColor, '#122925')

  // Changing specific fields writes overrides only for modified fields while keeping others null.
  const partialOverridePatch = buildTargetConfigPatch(
    {
      ...baseDraft,
      title: '  精选片库  ',
      subtitle: '   ',
      template: 'hero_backdrop',
      fontScale: 'large',
      colorMode: 'custom',
      bgColor: '182235',
      pinnedItemIds: ['1', ' 2 ', '1'],
      excludedItemIds: ['9'],
      excluded: true,
    },
    baseTarget,
    globalConfig,
  )
  assert.deepEqual(partialOverridePatch, {
    Template: 'hero_backdrop',
    AspectRatio: null,
    Title: '精选片库',
    Subtitle: null,
    Font: null,
    EnglishFont: null,
    FontScale: 'large',
    SelectionMode: null,
    ColorMode: 'custom',
    BgColor: '#182235',
    PinnedItemIds: ['1', '2'],
    ExcludedItemIds: ['9'],
    Excluded: true,
  })

  // Explicitly configured non-null fields on target.Config remain preserved unless cleared.
  const explicitTarget = makeTarget({
    Config: makeTargetConfig({
      Template: 'diagonal_collage',
      AspectRatio: 'landscape_16x9',
      Title: '旧标题',
      Font: 'smiley_sans',
      EnglishFont: 'montserrat_bold',
      FontScale: 'standard',
      SelectionMode: 'top_rated',
      ColorMode: 'auto_palette',
    }),
  })
  const explicitDraft = createCoverDraft(explicitTarget, globalConfig)
  const explicitSavedPatch = buildTargetConfigPatch(
    { ...explicitDraft, title: '   ' },
    explicitTarget,
    globalConfig,
  )
  assert.deepEqual(explicitSavedPatch, {
    Template: 'diagonal_collage',
    AspectRatio: 'landscape_16x9',
    Title: null,
    Subtitle: null,
    Font: 'smiley_sans',
    EnglishFont: 'montserrat_bold',
    FontScale: 'standard',
    SelectionMode: 'top_rated',
    ColorMode: 'auto_palette',
    BgColor: null,
    PinnedItemIds: [],
    ExcludedItemIds: [],
    Excluded: false,
  })
})

test('validateHexColor and normalizeHexColor accept valid hex formats and reject invalid input', () => {
  assert.equal(normalizeHexColor('#182235'), '#182235')
  assert.equal(normalizeHexColor('  #AABBCC  '), '#aabbcc')
  assert.equal(normalizeHexColor('2b1420'), '#2b1420')
  assert.equal(normalizeHexColor('#f0a'), '#ff00aa')
  assert.equal(normalizeHexColor('09f'), '#0099ff')
  assert.equal(normalizeHexColor(''), null)
  assert.equal(normalizeHexColor('#12345'), null)
  assert.equal(normalizeHexColor('#1234567'), null)
  assert.equal(normalizeHexColor('#gggggg'), null)
  assert.equal(normalizeHexColor('rgb(0,0,0)'), null)

  assert.deepEqual(validateHexColor('#2D2113'), { ok: true, value: '#2d2113' })
  assert.equal(validateHexColor('not-a-color').ok, false)
})

test('validateFontFile accepts .ttf/.otf/.ttc up to 25MB and rejects unsupported or oversized files', () => {
  assert.deepEqual(validateFontFile({ name: 'SmileySans.ttf', size: 1024 }), {
    ok: true,
    extension: '.ttf',
  })
  assert.deepEqual(validateFontFile({ name: 'SourceHanSerif.OTF', size: MAX_FONT_FILE_BYTES }), {
    ok: true,
    extension: '.otf',
  })
  assert.deepEqual(validateFontFile({ name: 'PingFang.ttc', size: 5_000_000 }), {
    ok: true,
    extension: '.ttc',
  })

  assert.equal(validateFontFile(null).ok, false)
  assert.equal(validateFontFile({ name: 'font.woff2', size: 2048 }).ok, false)
  assert.equal(validateFontFile({ name: 'font.woff', size: 2048 }).ok, false)
  assert.equal(validateFontFile({ name: 'readme.txt', size: 512 }).ok, false)
  assert.equal(validateFontFile({ name: '.ttf', size: 512 }).ok, false)
  assert.equal(validateFontFile({ name: 'empty.ttf', size: 0 }).ok, false)
  assert.equal(validateFontFile({ name: 'too-big.otf', size: MAX_FONT_FILE_BYTES + 1 }).ok, false)
})

test('countEligibleBatchTargets handles respectManualCovers, force, and excluded targets accurately', () => {
  const targets: CoverTargetSummaryDto[] = [
    makeTarget({ TargetKey: 'library:1', Name: '无封面库', HasPrimaryImage: false }),
    makeTarget({ TargetKey: 'library:2', Name: '自动封面库', HasPrimaryImage: true, IsGeneratedCover: true }),
    makeTarget({ TargetKey: 'library:3', Name: '手动封面库', HasPrimaryImage: true, HasManualCover: true }),
    makeTarget({
      TargetKey: 'collection:4',
      Kind: 'collection',
      Name: '排除的合集',
      HasPrimaryImage: true,
      HasManualCover: true,
      Config: makeTargetConfig({ Excluded: true }),
    }),
    makeTarget({
      TargetKey: 'library:5',
      Name: '排除的无封面库',
      Config: makeTargetConfig({ Excluded: true }),
    }),
  ]

  // respectManual=true, force=false: skips manual (1) and excluded (2), generates 2
  const conservative = countEligibleBatchTargets(targets, true, false)
  assert.deepEqual(conservative, {
    total: 5,
    eligible: 2,
    skippedManual: 1,
    skippedExcluded: 2,
    eligibleTargetKeys: ['library:1', 'library:2'],
  })

  // respectManual=true, force=true: force overrides manual covers, still skips excluded (2)
  const forced = countEligibleBatchTargets(targets, true, true)
  assert.deepEqual(forced, {
    total: 5,
    eligible: 3,
    skippedManual: 0,
    skippedExcluded: 2,
    eligibleTargetKeys: ['library:1', 'library:2', 'library:3'],
  })

  // respectManual=false, force=false: manual covers are eligible, still skips excluded (2)
  const overwriteManual = countEligibleBatchTargets(targets, false, false)
  assert.deepEqual(overwriteManual, {
    total: 5,
    eligible: 3,
    skippedManual: 0,
    skippedExcluded: 2,
    eligibleTargetKeys: ['library:1', 'library:2', 'library:3'],
  })

  // respectManual=false, force=true: same 3 eligible, 2 excluded
  const bothOverwrite = countEligibleBatchTargets(targets, false, true)
  assert.deepEqual(bothOverwrite, {
    total: 5,
    eligible: 3,
    skippedManual: 0,
    skippedExcluded: 2,
    eligibleTargetKeys: ['library:1', 'library:2', 'library:3'],
  })
})

test('formatTargetBadge returns status pills with proper precedence', () => {
  assert.deepEqual(
    formatTargetBadge(
      makeTarget({
        HasPrimaryImage: true,
        HasManualCover: true,
        Config: makeTargetConfig({ Excluded: true }),
      }),
    ),
    { label: '已排除', tone: 'neutral' },
  )

  assert.deepEqual(
    formatTargetBadge(
      makeTarget({
        HasPrimaryImage: true,
        HasManualCover: true,
        IsGeneratedCover: false,
      }),
    ),
    { label: '手动封面', tone: 'warning' },
  )

  assert.deepEqual(
    formatTargetBadge(
      makeTarget({
        HasPrimaryImage: true,
        HasManualCover: false,
        IsGeneratedCover: true,
      }),
    ),
    { label: '自动封面', tone: 'success' },
  )

  assert.deepEqual(
    formatTargetBadge(
      makeTarget({
        HasPrimaryImage: false,
        HasManualCover: false,
        IsGeneratedCover: false,
      }),
    ),
    { label: '暂无封面', tone: 'neutral' },
  )
})

test('groupCoverTargets, font option helpers, and batch result summary format cleanly', () => {
  const physical = makeTarget({ TargetKey: 'library:1', Kind: 'library', IsVirtual: false })
  const virtual = makeTarget({ TargetKey: 'library:2', Kind: 'library', IsVirtual: true })
  const collection = makeTarget({ TargetKey: 'collection:3', Kind: 'collection' })

  const grouped = groupCoverTargets([collection, virtual, physical])
  assert.deepEqual(grouped.physicalLibraries.map(item => item.TargetKey), ['library:1'])
  assert.deepEqual(grouped.virtualLibraries.map(item => item.TargetKey), ['library:2'])
  assert.deepEqual(grouped.collections.map(item => item.TargetKey), ['collection:3'])

  const fonts: CoverFontInfo[] = makeGlobalConfig().Fonts
  assert.deepEqual(
    getChineseFontOptions(fonts).map(font => font.Id),
    ['smiley_sans', 'lxgw_wenkai', 'source_han_serif', 'custom_brand'],
  )
  assert.equal(getEnglishFontOptions(fonts)[0]?.Id, 'montserrat_bold')
  assert.equal(formatFontOptionLabel(fonts[0]), '得意黑')
  assert.equal(formatFontOptionLabel(fonts[4]), '自定义黑体（自定义）')
  assert.equal(
    formatFontOptionLabel({ ...fonts[4], Available: false }),
    '自定义黑体（自定义 · 不可用）',
  )

  assert.equal(
    formatBatchResultSummary({
      Generated: 5,
      SkippedManual: 2,
      SkippedExcluded: 0,
      Failed: 1,
      Results: [],
    }),
    '已生成 5 · 跳过手动 2 · 失败 1',
  )
  assert.equal(
    formatBatchResultSummary({
      Generated: 3,
      SkippedManual: 1,
      SkippedExcluded: 2,
      Failed: 0,
      Results: [],
    }),
    '已生成 3 · 跳过手动 1 · 跳过排除 2 · 失败 0',
  )
})

test('resolveCoverPreviewDebounceMs distinguishes initial load, 120ms discrete changes, 360ms typing, and invalid hex pause', () => {
  const globalConfig = makeGlobalConfig()
  const baseTarget = makeTarget()
  const baseDraft = createCoverDraft(baseTarget, globalConfig)
  const baseState = { draft: baseDraft, seed: 1 }

  // Initial load fires immediately (0ms)
  assert.equal(resolveCoverPreviewDebounceMs(null, null, baseState), 0)

  // Identical payload (or toggling non-preview `excluded` flag only) does not schedule a preview
  assert.equal(resolveCoverPreviewDebounceMs(baseState, baseState, baseState), null)
  assert.equal(
    resolveCoverPreviewDebounceMs(baseState, baseState, {
      draft: { ...baseDraft, excluded: true },
      seed: 1,
    }),
    null,
  )

  // Discrete option changes use 120ms debounce
  assert.equal(
    resolveCoverPreviewDebounceMs(baseState, baseState, {
      draft: { ...baseDraft, template: 'layered_fan' },
      seed: 1,
    }),
    DISCRETE_PREVIEW_DEBOUNCE_MS,
  )
  assert.equal(
    resolveCoverPreviewDebounceMs(baseState, baseState, {
      draft: { ...baseDraft, fontScale: 'large' },
      seed: 1,
    }),
    DISCRETE_PREVIEW_DEBOUNCE_MS,
  )
  assert.equal(
    resolveCoverPreviewDebounceMs(baseState, baseState, {
      draft: baseDraft,
      seed: 2,
    }),
    DISCRETE_PREVIEW_DEBOUNCE_MS,
  )

  // Title, subtitle, and valid custom hex edits use 360ms debounce
  const typedTitle = { draft: { ...baseDraft, title: '年度十佳' }, seed: 1 }
  assert.equal(resolveCoverPreviewDebounceMs(baseState, baseState, typedTitle), TYPING_PREVIEW_DEBOUNCE_MS)

  const customColorState = {
    draft: { ...baseDraft, colorMode: 'custom' as const, bgColor: '#182235' },
    seed: 1,
  }
  assert.equal(
    resolveCoverPreviewDebounceMs(baseState, baseState, customColorState),
    DISCRETE_PREVIEW_DEBOUNCE_MS,
  )
  assert.equal(
    resolveCoverPreviewDebounceMs(customColorState, customColorState, {
      draft: { ...customColorState.draft, bgColor: '#18' },
      seed: 1,
    }),
    null,
  )
  assert.equal(
    resolveCoverPreviewDebounceMs(customColorState, customColorState, {
      draft: { ...customColorState.draft, bgColor: '#2b1420' },
      seed: 1,
    }),
    TYPING_PREVIEW_DEBOUNCE_MS,
  )
})

test('batch defaults omit target-specific data and compare normalized colors', () => {
  const config = makeGlobalConfig({ DefaultBgColor: '#aabbcc', Targets: [makeTarget()] })
  const defaults = coverDefaults(config)
  assert.equal('Targets' in defaults, false)
  assert.equal('Fonts' in defaults, false)
  assert.equal('ExcludedTargetKeys' in defaults, false)
  assert.equal(coverDefaultsChanged({ ...defaults, DefaultBgColor: 'ABC' }, config), false)
  assert.equal(coverDefaultsChanged({ ...defaults, DefaultBgColor: '#fff' }, config), true)
  assert.equal(coverDefaultsChanged({ ...defaults, RespectManualCovers: false }, config), true)
  assert.equal(coverDefaultsChanged({ ...defaults, DefaultFont: 'custom' }, config), true)
})
