import { cn } from '../../lib/utils'
import { COVER_TEMPLATES, type CoverTemplate } from '../../pages/coverGeneratorLogic'

function TemplateSchematic({ template, active }: { template: CoverTemplate; active: boolean }) {
  const accentFill = active ? 'bg-accent/35 border-accent/60' : 'bg-ink/10 border-line-strong'
  const cardFill = active ? 'bg-accent/20 border-accent/45' : 'bg-subtle border-line-strong'
  const titleBar = active ? 'bg-accent/70' : 'bg-ink/35'
  const subBar = active ? 'bg-accent/40' : 'bg-ink/20'

  if (template === 'diagonal_collage') {
    return (
      <div className="relative h-12 w-full overflow-hidden rounded-md border border-line bg-canvas/90">
        <div className="absolute -right-2 -top-2 flex gap-1 rotate-[-14deg] opacity-90">
          <div className="flex flex-col gap-1">
            <div className={cn('h-7 w-5 rounded-[3px] border', cardFill)} />
            <div className={cn('h-7 w-5 rounded-[3px] border', accentFill)} />
          </div>
          <div className="flex flex-col gap-1 translate-y-2">
            <div className={cn('h-7 w-5 rounded-[3px] border', accentFill)} />
            <div className={cn('h-7 w-5 rounded-[3px] border', cardFill)} />
          </div>
          <div className="flex flex-col gap-1 -translate-y-1">
            <div className={cn('h-7 w-5 rounded-[3px] border', cardFill)} />
            <div className={cn('h-7 w-5 rounded-[3px] border', accentFill)} />
          </div>
        </div>
        <div className="relative z-10 flex h-full w-3/5 flex-col justify-center gap-1 bg-gradient-to-r from-surface via-surface/90 to-transparent pl-2.5">
          <div className={cn('h-2 w-12 rounded-full', titleBar)} />
          <div className={cn('h-1.5 w-8 rounded-full', subBar)} />
        </div>
      </div>
    )
  }

  if (template === 'layered_fan') {
    return (
      <div className="relative h-12 w-full overflow-hidden rounded-md border border-line bg-canvas/90">
        <div className="absolute right-3 top-1.5 flex items-center">
          <div className={cn('h-9 w-6 -rotate-12 rounded-[3px] border shadow-2xs', cardFill)} />
          <div className={cn('h-9 w-6 -ml-3 z-10 rounded-[3px] border shadow-xs', accentFill)} />
          <div className={cn('h-9 w-6 -ml-3 rotate-12 rounded-[3px] border shadow-2xs', cardFill)} />
        </div>
        <div className="relative z-10 flex h-full w-1/2 flex-col justify-center gap-1 pl-2.5">
          <div className={cn('h-2 w-11 rounded-full', titleBar)} />
          <div className={cn('h-1.5 w-7 rounded-full', subBar)} />
        </div>
      </div>
    )
  }

  if (template === 'hero_backdrop') {
    return (
      <div className="relative h-12 w-full overflow-hidden rounded-md border border-line bg-canvas/90">
        <div className={cn('absolute inset-0 opacity-60', active ? 'bg-gradient-to-tr from-accent/25 via-transparent to-accent/10' : 'bg-gradient-to-tr from-ink/15 via-transparent to-ink/5')} />
        <div className={cn('absolute right-2.5 top-2 h-6 w-10 rounded-[3px] border opacity-70', cardFill)} />
        <div className="relative z-10 flex h-full flex-col justify-end gap-1 p-2">
          <div className={cn('h-2 w-14 rounded-full', titleBar)} />
          <div className={cn('h-1.5 w-9 rounded-full', subBar)} />
        </div>
      </div>
    )
  }

  return (
    <div className="relative h-12 w-full overflow-hidden rounded-md border border-line bg-canvas/90 p-1.5">
      <div className="grid h-full grid-cols-4 gap-1">
        <div className={cn('rounded-[3px] border', accentFill)} />
        <div className={cn('rounded-[3px] border', cardFill)} />
        <div className={cn('rounded-[3px] border', cardFill)} />
        <div className={cn('rounded-[3px] border', accentFill)} />
      </div>
      <div className="pointer-events-none absolute inset-x-0 bottom-0 flex flex-col items-center justify-end gap-0.5 bg-gradient-to-t from-surface/95 via-surface/65 to-transparent pb-1 pt-2">
        <div className={cn('h-1.5 w-11 rounded-full', titleBar)} />
        <div className={cn('h-1 w-7 rounded-full', subBar)} />
      </div>
    </div>
  )
}

export default function TemplateSelectorGrid({
  value,
  onChange,
  disabled,
  compact = false,
}: {
  value: CoverTemplate
  onChange: (next: CoverTemplate) => void
  disabled?: boolean
  compact?: boolean
}) {
  return (
    <div className={cn('grid gap-2.5', compact ? 'grid-cols-2 lg:grid-cols-4' : 'grid-cols-1 sm:grid-cols-2')}>
      {COVER_TEMPLATES.map(template => {
        const active = value === template.id
        return (
          <button
            key={template.id}
            type="button"
            disabled={disabled}
            onClick={() => onChange(template.id)}
            className={cn(
              'group flex flex-col gap-2 rounded-xl border p-2.5 text-left transition-colors',
              active
                ? 'border-accent bg-accent-soft/75 text-ink'
                : 'border-line bg-surface hover:border-line-strong hover:bg-subtle/60',
            )}
          >
            <TemplateSchematic template={template.id} active={active} />
            <div className="min-w-0 space-y-0.5">
              <div className="flex items-center justify-between gap-1.5">
                <span className="text-[13px] font-semibold text-ink truncate">{template.name}</span>
                <span
                  className={cn(
                    'shrink-0 rounded-full px-1.5 py-0.5 text-[10px] font-medium',
                    active ? 'bg-accent/15 text-accent' : 'bg-subtle text-ink-faint',
                  )}
                >
                  {template.recommendedAspectLabel}
                </span>
              </div>
              <p className="text-[11.5px] leading-snug text-ink-muted line-clamp-2">
                {template.description}
              </p>
            </div>
          </button>
        )
      })}
    </div>
  )
}
