/**
 * End-to-end benchmark of entry-tree operations (create / move / remove +
 * settle), mirroring `examples/tree_bench.rs` in the Rust port.
 *
 * This copy lives in the Rust repository so the exact JS workload is
 * reviewable side by side with the Rust example.  The benchmark body is
 * identical to upstream `cordis/bench/tree-bench.ts` (commit 8cc9e33);
 * only the imports are changed: the two upstream packages are resolved
 * from the JS reference checkout pointed to by $JS_CORDIS_ROOT instead of
 * relying on the checkout-relative layout.
 *
 * Workloads:
 *
 * - serial_create: issue N creates one after another, settle once.
 * - parallel_create: start N creates concurrently (single event loop), settle.
 * - mixed: pre-create G groups, then `workers` concurrent workers each
 *   create / move / remove their own entries, settle once.
 * - same_entry_contention: concurrent updates of one shared entry between
 *   groups. JS resolves the entry once and mutates the object, so it never
 *   throws on stale ids (the Rust side resolves by short id and returns
 *   errors instead of panicking; its benchmark counts errors and fails the
 *   run if any occur).
 *
 * Every workload reports end-to-end wall time (first op issued -> tree
 * settled) with the same `key=value` format as the Rust side.
 *
 * Usage (inside the JS checkout, after `yarn install`):
 *   yarn tsx /path/to/cordis-rs/bench/tree-bench.mts [workers] [size] [rounds]
 */

import { performance } from 'node:perf_hooks'
import { homedir } from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'

const jsRoot = process.env.JS_CORDIS_ROOT ?? path.join(homedir(), 'codespace', 'cordis')
const core = await import(pathToFileURL(path.join(jsRoot, 'packages/core/src/index.ts')))
const loader = await import(pathToFileURL(path.join(jsRoot, 'packages/loader/src/index.ts')))
const { Context } = core
const { EntryTree, Group, Loader } = loader
type Context = InstanceType<typeof core.Context>
type EntryTree = InstanceType<typeof loader.EntryTree>
type Group = InstanceType<typeof loader.Group>
type Loader = InstanceType<typeof loader.Loader>

class BenchLoader extends Loader {
  private modules = new Map<string, unknown>()

  mock(name: string, apply: unknown) {
    this.modules.set(name, apply)
    return name
  }

  async import(name: string) {
    if (name === '@cordisjs/plugin-group') return Group
    return this.modules.get(name)
  }
}

async function newTree(): Promise<EntryTree> {
  const ctx = new Context()
  await ctx.plugin(BenchLoader)
  const loader = ctx.loader as BenchLoader
  loader.mock('noop', () => {})
  return loader
}

async function serialCreate(tree: EntryTree, n: number) {
  const t0 = performance.now()
  for (let i = 0; i < n; i++) {
    await tree.create({ id: `e${i}`, name: 'noop' }, null, 0)
  }
  await tree.await()
  return performance.now() - t0
}

async function parallelCreate(tree: EntryTree, workers: number, n: number) {
  const per = Math.floor(n / workers)
  const extra = n % workers
  const t0 = performance.now()
  await Promise.all(Array.from({ length: workers }, async (_, w) => {
    const count = per + (w < extra ? 1 : 0)
    for (let i = 0; i < count; i++) {
      await tree.create({ id: `w${w}-${i}`, name: 'noop' }, null, 0)
    }
  }))
  await tree.await()
  return performance.now() - t0
}

async function mixed(
  tree: EntryTree,
  workers: number,
  groups: number,
  creates: number,
  moves: number,
  removes: number,
) {
  const groupIds: string[] = []
  for (let i = 0; i < groups; i++) {
    groupIds.push(await tree.create({
      id: `g${i}`,
      name: '@cordisjs/plugin-group',
      group: true,
      config: [],
    }, null, 0))
  }
  await tree.await()
  const t0 = performance.now()
  await Promise.all(Array.from({ length: workers }, async (_, w) => {
    const mine: string[] = []
    for (let i = 0; i < creates; i++) {
      mine.push(await tree.create({ id: `w${w}-${i}`, name: 'noop' }, null, 0))
    }
    // The store is keyed by the short id, so it keeps resolving the entry
    // wherever it currently lives (the Rust side re-resolves the full path).
    for (let round = 0; round < moves; round++) {
      await tree.update(mine[round % creates], {}, groupIds[(w + round) % groups])
    }
    for (let i = 0; i < removes; i++) {
      tree.remove(mine[i])
    }
  }))
  await tree.await()
  return performance.now() - t0
}

async function sameEntryContention(tree: EntryTree, workers: number, ops: number) {
  const groupIds: string[] = []
  for (let i = 0; i < 4; i++) {
    groupIds.push(await tree.create({
      id: `g${i}`,
      name: '@cordisjs/plugin-group',
      group: true,
      config: [],
    }, null, 0))
  }
  await tree.create({ id: 'victim', name: 'noop' }, null, 0)
  await tree.await()
  const per = Math.floor(ops / workers)
  const extra = ops % workers
  const t0 = performance.now()
  await Promise.all(Array.from({ length: workers }, async (_, w) => {
    const count = per + (w < extra ? 1 : 0)
    for (let round = 0; round < count; round++) {
      await tree.update('victim', {}, groupIds[(w + round) % groupIds.length])
    }
  }))
  await tree.await()
  return performance.now() - t0
}

function median(samples: number[]) {
  return samples.sort((a, b) => a - b)[Math.floor(samples.length / 2)]
}

function report(name: string, ops: number, samples: number[]) {
  const best = median(samples)
  console.log(`${name}_ms=${best.toFixed(3)} ${name}_ops=${ops} ${name}_ops_s=${Math.round(ops / (best / 1000))}`)
}

async function main() {
  const [, , workersRaw, sizeRaw, roundsRaw] = process.argv
  const workers = Number(workersRaw ?? 4)
  const size = Number(sizeRaw ?? 1000)
  const rounds = Number(roundsRaw ?? 5)
  if (!Number.isInteger(workers) || workers < 1 || !Number.isInteger(size) || size < 1 || !Number.isInteger(rounds) || rounds < 1) {
    console.error('workers, size and rounds must be integers >= 1')
    process.exit(1)
  }
  console.log(`workers=${workers} size=${size} rounds=${rounds}`)

  // Warm-up (fresh tree per workload).
  await serialCreate(await newTree(), Math.min(size, 100))
  await parallelCreate(await newTree(), workers, Math.min(size, 100))
  await mixed(await newTree(), workers, 4, 10, 10, 2)
  await sameEntryContention(await newTree(), workers, 20)

  {
    const samples: number[] = []
    for (let round = 0; round < rounds; round++) {
      samples.push(await serialCreate(await newTree(), size))
    }
    report('serial_create', size, samples)
  }
  {
    const samples: number[] = []
    for (let round = 0; round < rounds; round++) {
      samples.push(await parallelCreate(await newTree(), workers, size))
    }
    report('parallel_create', size, samples)
  }
  {
    const createsPerWorker = Math.max(1, Math.floor(size / workers))
    const samples: number[] = []
    for (let round = 0; round < rounds; round++) {
      samples.push(await mixed(
        await newTree(),
        workers,
        8,
        createsPerWorker,
        createsPerWorker * 2,
        Math.floor(createsPerWorker / 4),
      ))
    }
    report('mixed', workers * (createsPerWorker * 3 + Math.floor(createsPerWorker / 4)), samples)
  }
  {
    const samples: number[] = []
    for (let round = 0; round < rounds; round++) {
      samples.push(await sameEntryContention(await newTree(), workers, size))
    }
    report('same_entry_contention', size, samples)
  }
}

void main()
