import assert from 'node:assert/strict'
import { test } from 'node:test'
import { shownExcerpt, textCoverText } from '../src/format.ts'

const post = {
  id: 1,
  title: 'LocalSend',
  excerpt: 'Moving files between a phone and a computer should not need a cloud account.',
  excerpt_zh: '在手机和电脑之间传文件，本不该需要云账户。',
}

test('an English excerpt shows translated only when wanted and translated', () => {
  assert.equal(shownExcerpt(post, true), post.excerpt_zh)
  assert.equal(shownExcerpt(post, false), post.excerpt)
  assert.equal(shownExcerpt({ excerpt: 'Plain' }, true), 'Plain')
})

test('a card without a picture shows the translation, or the title when it is too short', () => {
  assert.equal(textCoverText(post, true), post.excerpt_zh)
  assert.equal(textCoverText(post), post.excerpt)
  assert.equal(textCoverText({ ...post, excerpt_zh: '短' }, true), post.title)
})
