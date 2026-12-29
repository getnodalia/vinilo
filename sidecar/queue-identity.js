// SPDX-License-Identifier: GPL-3.0-or-later
'use strict';

const { randomUUID } = require('node:crypto');

const IDENTITY_KEY_RE = /(?:id|identifier|uuid)$|^playback/i;
const REDACTED_KEY_RE = /token|secret|credential|authorization/i;

function isObjectLike(value) {
  return Boolean(value) && (typeof value === 'object' || typeof value === 'function');
}

function safeOwnNames(target) {
  if (!isObjectLike(target)) {
    return [];
  }
  try {
    return Object.getOwnPropertyNames(target).sort((a, b) => a.localeCompare(b));
  } catch {
    return [];
  }
}

function safeProtoNames(target) {
  if (!isObjectLike(target)) {
    return [];
  }
  try {
    const proto = Object.getPrototypeOf(target);
    if (!isObjectLike(proto)) {
      return [];
    }
    return Object.getOwnPropertyNames(proto)
      .filter((key) => key !== 'constructor')
      .sort((a, b) => a.localeCompare(b));
  } catch {
    return [];
  }
}

function extractSafeIdentity(target, keys) {
  const fields = {};
  if (!isObjectLike(target)) {
    return fields;
  }
  for (const key of keys) {
    if (!IDENTITY_KEY_RE.test(key) || REDACTED_KEY_RE.test(key)) {
      continue;
    }
    let val;
    try {
      val = target[key];
    } catch {
      continue;
    }
    const kind = typeof val;
    if (kind === 'string' || kind === 'number' || kind === 'boolean') {
      fields[key] = val;
    } else if (kind === 'bigint') {
      fields[key] = val.toString();
    }
  }
  return fields;
}

/**
 * Allocate stable, generation-scoped opaque identifiers for JS queue item objects
 * without mutating the objects themselves.
 */
function createOccurrenceId(generation = randomUUID()) {
  const registry = new WeakMap();
  let seq = 1;

  return function resolveOccurrenceId(item) {
    if (!isObjectLike(item)) {
      return null;
    }
    const existing = registry.get(item);
    if (existing !== undefined) {
      return existing;
    }
    const assigned = `${generation}:${seq}`;
    seq += 1;
    registry.set(item, assigned);
    return assigned;
  };
}

/**
 * Build a diagnostic probe that inspects queue items, tracks distinct property shapes,
 * and records non-sensitive scalar identity fields alongside opaque object references.
 */
function createQueueIdentityProbe(occurrenceId = createOccurrenceId()) {
  const shapes = new Map();
  let nextShapeId = 1;

  return function probeQueue(items) {
    const list = Array.from(items || []);
    return list.map((item, index) => {
      const ownKeys = safeOwnNames(item);
      const prototypeKeys = safeProtoNames(item);
      const mergedKeys = Array.from(new Set([...ownKeys, ...prototypeKeys])).sort((a, b) =>
        a.localeCompare(b)
      );

      const sig = JSON.stringify([ownKeys, prototypeKeys]);
      let shape = shapes.get(sig);
      let isNewShape = false;
      if (shape === undefined) {
        shape = nextShapeId;
        nextShapeId += 1;
        shapes.set(sig, shape);
        isNewShape = true;
      }

      const entry = {
        index,
        reference: occurrenceId(item),
        shape,
        identity: extractSafeIdentity(item, mergedKeys),
      };
      if (isNewShape) {
        entry.ownKeys = ownKeys;
        entry.prototypeKeys = prototypeKeys;
      }
      return entry;
    });
  };
}

module.exports = {
  createOccurrenceId,
  createQueueIdentityProbe,
};
