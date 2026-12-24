import assert from 'node:assert/strict'
import test from 'node:test'
import { scrapeBadge } from '../src/pages/metadataIssues.js'

const item = { ScrapeStatus: null, ScrapeError: null, HasProviderId: false, HasOverview: false }

test('failed and no-match attempts take precedence over missing fields', () => {
  const error = 'provider failed (api_key=[REDACTED])'
  const failed = scrapeBadge({ ...item, ScrapeStatus: 'failed', ScrapeError: error })
  assert.equal(failed?.label, '刮削失败')
  assert.equal(failed?.detail, error)
  const noMatch = scrapeBadge({ ...item, ScrapeStatus: 'no_match', ScrapeError: error })
  assert.equal(noMatch?.label, '无结果')
  assert.notEqual(noMatch?.detail, error)
})

test('metadata completeness is independent of scrape success', () => {
  assert.equal(scrapeBadge(item)?.label, '未匹配')
  assert.equal(scrapeBadge({ ...item, HasProviderId: true, ScrapeStatus: 'ok' })?.label, '缺简介')
  assert.equal(scrapeBadge({ ...item, HasProviderId: true, HasOverview: true }), null)
})
