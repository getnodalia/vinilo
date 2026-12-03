// SPDX-FileCopyrightText: 2026 Daniel Miguel Tejedor
// SPDX-License-Identifier: GPL-3.0-or-later

const test = require('node:test')
const assert = require('node:assert/strict')

const { createSlimPage } = require('./slim-page')

test('a hidden window skips pictures and fonts', () => {
  const skip = createSlimPage({ enabled: true, shown: () => false })
  assert.equal(skip('image'), true)
  assert.equal(skip('font'), true)
})

test('everything playback is made of goes through', () => {
  const skip = createSlimPage({ enabled: true, shown: () => false })
  for (const type of ['mainFrame', 'subFrame', 'script', 'xhr', 'fetch', 'media', 'webSocket', 'other']) {
    assert.equal(skip(type), false, type)
  }
})

test('a window on screen gets its pictures, so Apple\'s sign-in looks right', () => {
  let shown = false
  const skip = createSlimPage({ enabled: true, shown: () => shown })
  assert.equal(skip('image'), true)
  shown = true
  assert.equal(skip('image'), false)
  shown = false
  assert.equal(skip('image'), true)
})

test('turned off, it skips nothing', () => {
  const skip = createSlimPage({ enabled: false, shown: () => false })
  assert.equal(skip('image'), false)
})
