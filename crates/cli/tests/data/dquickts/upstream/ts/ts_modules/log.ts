// dquickts tests/ts_modules/log.ts at 6a051e88d97c, unchanged; see ../../LICENSE.
// evaluation log of the test modules
export const entries: string[] = [];
export function log(name: string): void {
    entries.push(name);
}
