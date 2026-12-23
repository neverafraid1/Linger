declare module 'node:test' {
  type TestFn = () => void | Promise<void>
  export default function test(name: string, fn: TestFn): void
  export function describe(name: string, fn: () => void): void
  export function it(name: string, fn: TestFn): void
}

declare module 'node:assert/strict' {
  const assert: {
    ok(value: unknown, message?: string): asserts value
    equal<T>(actual: T, expected: T, message?: string): void
    notEqual<T>(actual: T, expected: T, message?: string): void
    deepEqual<T>(actual: T, expected: T, message?: string): void
    throws(fn: () => unknown, error?: RegExp | ((err: unknown) => boolean), message?: string): void
    rejects(fn: Promise<unknown> | (() => Promise<unknown>), error?: RegExp | ((err: unknown) => boolean), message?: string): Promise<void>
  }
  export default assert
}
