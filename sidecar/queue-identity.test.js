// SPDX-License-Identifier: GPL-3.0-or-later
'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { createOccurrenceId, createQueueIdentityProbe } = require('./queue-identity');

test('occurrence ids stay stable per reference and distinguish equal copies', () => {
  const idOf = createOccurrenceId('generation-a');
  const first = { id: 'song-a' };
  const second = { id: 'song-a' };

  assert.equal(idOf(first), idOf(first));
  assert.notEqual(idOf(first), idOf(second));
  assert.equal(idOf(null), null);
  assert.equal(idOf('primitive'), null);
});

test('distinct generations never collide on assigned ids', () => {
  const genA = createOccurrenceId('generation-a');
  const genB = createOccurrenceId('generation-b');
  const itemA = { id: 'song-a' };
  const itemB = { id: 'song-a' };

  assert.notEqual(genA(itemA), genB(itemB));
});

test('duplicate items receive distinct references and surviving items retain theirs', () => {
  const probe = createQueueIdentityProbe(createOccurrenceId('gen-dup'));
  const first = { id: 'track-1', playbackId: 'pb-1' };
  const second = { id: 'track-1', playbackId: 'pb-1' };

  const both = probe([first, second]);
  assert.equal(both.length, 2);
  assert.notEqual(both[0].reference, both[1].reference);

  const afterRemove = probe([second]);
  assert.equal(afterRemove.length, 1);
  assert.equal(afterRemove[0].reference, both[1].reference);
});

test('identity extraction keeps scalar id fields and excludes secrets and nested objects', () => {
  const probe = createQueueIdentityProbe(createOccurrenceId('gen-redact'));
  const sample = {
    id: 'song-42',
    queueItemId: 'qi-9',
    licenseKey: 'lic-ignored',
    secretToken: 'should-never-appear',
    metadata: { id: 'nested-ignored' },
  };

  const [entry] = probe([sample]);
  assert.deepEqual(entry.identity, {
    id: 'song-42',
    queueItemId: 'qi-9',
  });
});

test('replacing a wrapper object with a fresh equal object yields a new reference', () => {
  const probe = createQueueIdentityProbe(createOccurrenceId('gen-wrap'));
  const [before] = probe([{ id: 'song-a' }]);
  const [after] = probe([{ id: 'song-a' }]);

  assert.notEqual(before.reference, after.reference);
});

test('opaque proxies with throwing prototype traps are probed safely', () => {
  const probe = createQueueIdentityProbe(createOccurrenceId('gen-proxy'));
  const hostile = new Proxy(
    {},
    {
      getPrototypeOf() {
        throw new Error('blocked prototype access');
      },
    }
  );

  assert.doesNotThrow(() => {
    const [entry] = probe([hostile]);
    assert.equal(typeof entry.reference, 'string');
  });
});

test('identical shapes reuse the same shape id and only emit ownKeys on first sighting', () => {
  const probe = createQueueIdentityProbe(createOccurrenceId('gen-shape'));
  const [first, second] = probe([{ id: 'a' }, { id: 'b' }]);

  assert.equal(first.shape, second.shape);
  assert.deepEqual(first.ownKeys, ['id']);
  assert.equal(second.ownKeys, undefined);
});
