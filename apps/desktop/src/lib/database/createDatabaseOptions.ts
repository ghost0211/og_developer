import type { DatabaseUserIdentity } from "@/lib/database/databaseUserAdmin";

type QueryLikeResult = {
  columns: string[];
  rows: (string | number | boolean | null)[][];
};

export const OPENGAUSS_COMPATIBILITY_OPTIONS = ["A", "B", "PG", "C", "D", "M"] as const;
export const POSTGRES_ENCODING_OPTIONS = ["UTF8", "GBK", "SQL_ASCII", "LATIN1", "EUC_CN", "GB18030", "WIN1252"] as const;
export const POSTGRES_FALLBACK_TEMPLATE_OPTIONS = ["template0", "template1"] as const;
export const POSTGRES_COMMON_LOCALE_OPTIONS = ["C", "POSIX", "en_US.UTF-8", "zh_CN.UTF-8", "C.UTF-8"] as const;
export const POSTGRES_FALLBACK_TABLESPACE_OPTIONS = ["pg_default"] as const;
export const OPENGAUSS_TIMEZONE_OPTIONS = ["PRC", "Asia/Shanghai", "+08:00", "UTC", "+00:00"] as const;

export const POSTGRES_LIST_TEMPLATES_SQL = `
SELECT datname
FROM pg_catalog.pg_database
ORDER BY datistemplate DESC,
         CASE WHEN datname = 'template0' THEN 0 WHEN datname = 'template1' THEN 1 ELSE 2 END,
         datname;`.trim();

export const POSTGRES_LIST_TABLESPACES_SQL = `
SELECT spcname
FROM pg_catalog.pg_tablespace
WHERE spcname <> 'pg_global'
ORDER BY CASE WHEN spcname = 'pg_default' THEN 0 ELSE 1 END,
         spcname;`.trim();

export const POSTGRES_LIST_LOCALES_SQL = `
SELECT DISTINCT locale_name
FROM (
  SELECT collcollate AS locale_name FROM pg_catalog.pg_collation
  UNION
  SELECT collctype AS locale_name FROM pg_catalog.pg_collation
) locales
WHERE locale_name IS NOT NULL AND locale_name <> ''
ORDER BY locale_name
LIMIT 300;`.trim();

export function parseFirstStringColumn(result: QueryLikeResult | undefined, fallback: readonly string[]): string[] {
  if (!result) return [...fallback];
  const values = Array.from(
    new Set(
      result.rows
        .map((row) => {
          const value = row[0];
          return typeof value === "string" ? value.trim() : value == null ? "" : String(value).trim();
        })
        .filter(Boolean),
    ),
  );
  return values.length > 0 ? values : [...fallback];
}

export function mergeLocaleOptions(serverLocales: readonly string[]): string[] {
  return Array.from(new Set([...POSTGRES_COMMON_LOCALE_OPTIONS, ...serverLocales.map((value) => value.trim()).filter(Boolean)]));
}

export function normalizeOpenGaussCompatibility(value: string): string {
  const trimmed = value.trim();
  const upper = trimmed.toUpperCase();
  if ((OPENGAUSS_COMPATIBILITY_OPTIONS as readonly string[]).includes(upper)) return upper;
  return trimmed;
}

export function isOpenGaussTimezoneSupported(compatibility: string): boolean {
  const normalized = compatibility.trim().toUpperCase();
  return !normalized || normalized === "A";
}

export function needsTemplate0ForDatabaseOptions(input: { encoding: string; lcCollate: string; lcCtype: string }): boolean {
  return !!(input.encoding.trim() || input.lcCollate.trim() || input.lcCtype.trim());
}

export function parseCreateDatabaseConnectionLimit(raw: string): { value?: number; valid: boolean } {
  const trimmed = raw.trim();
  if (!trimmed) return { value: undefined, valid: true };
  if (!/^-?\d+$/.test(trimmed)) return { valid: false };
  const parsed = Number(trimmed);
  if (!Number.isSafeInteger(parsed) || parsed < -1 || parsed > 2147483647) return { valid: false };
  return { value: parsed, valid: true };
}

export function isSystemRoleName(name: string): boolean {
  return /^(gs_role_|pg_)/i.test(name.trim());
}

function userSortRank(user: DatabaseUserIdentity): number {
  const isSystem = isSystemRoleName(user.user);
  const canLogin = user.host.toUpperCase() === "LOGIN";
  if (!isSystem && canLogin) return 0;
  if (!isSystem) return 1;
  if (canLogin) return 2;
  return 3;
}

export function sortCreateDatabaseUsers(users: readonly DatabaseUserIdentity[]): DatabaseUserIdentity[] {
  return [...users].sort((left, right) => {
    const rankDiff = userSortRank(left) - userSortRank(right);
    if (rankDiff !== 0) return rankDiff;
    return left.user.localeCompare(right.user);
  });
}

export function filterCreateDatabaseUsers(users: readonly DatabaseUserIdentity[], query: string, labelOf: (user: DatabaseUserIdentity) => string): DatabaseUserIdentity[] {
  const normalized = query.trim().toLowerCase();
  if (!normalized) return [...users];
  return users.filter((user) => {
    const label = labelOf(user).toLowerCase();
    const host = user.host.toLowerCase();
    const plugin = (user.plugin ?? "").toLowerCase();
    return label.includes(normalized) || host.includes(normalized) || plugin.includes(normalized);
  });
}
