import type { OgPackageImportTablePlan, OgPackageInspectTable, OgPackageTableAction } from "@/lib/backend/api";

export type ExistingTableStrategy = "append" | "truncate" | "recreate" | "skip";

export interface OgPackageTablePlanRow {
  table: OgPackageInspectTable;
  selected: boolean;
  action: OgPackageTableAction;
  importData: boolean;
}

export function generateOgPackageImportId(): string {
  return `ogpkg-import-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
}

export function isInvalidPasswordError(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error ?? "");
  return message.includes("INVALID_PASSWORD");
}

export function availableActionsForTable(table: OgPackageInspectTable): OgPackageTableAction[] {
  if (!table.existsInTarget) {
    return table.hasStructure ? ["create", "skip"] : ["skip"];
  }
  return table.hasStructure ? ["append", "truncate", "recreate", "skip"] : ["append", "truncate", "skip"];
}

export function resolveExistingAction(table: OgPackageInspectTable, strategy: ExistingTableStrategy): OgPackageTableAction {
  if (strategy === "recreate" && !table.hasStructure) {
    return "truncate";
  }
  return strategy;
}

export function buildInitialTablePlanRows(tables: OgPackageInspectTable[], existingStrategy: ExistingTableStrategy): OgPackageTablePlanRow[] {
  return tables.map((table) => {
    if (!table.existsInTarget) {
      if (table.hasStructure) {
        return {
          table,
          selected: true,
          action: "create",
          importData: table.hasData,
        };
      }
      return {
        table,
        selected: false,
        action: "skip",
        importData: false,
      };
    }

    const action = resolveExistingAction(table, existingStrategy);
    const active = action !== "skip";
    return {
      table,
      selected: active,
      action,
      importData: active && table.hasData,
    };
  });
}

export function applyGlobalExistingStrategy(rows: OgPackageTablePlanRow[], strategy: ExistingTableStrategy): OgPackageTablePlanRow[] {
  return rows.map((row) => {
    if (!row.table.existsInTarget) return row;
    const action = resolveExistingAction(row.table, strategy);
    const active = action !== "skip";
    return {
      ...row,
      action,
      selected: active,
      importData: active && row.table.hasData,
    };
  });
}

export function buildOgPackageImportPlans(rows: OgPackageTablePlanRow[]): OgPackageImportTablePlan[] {
  return rows
    .filter((row) => row.selected && row.action !== "skip")
    .map((row) => ({
      tableName: row.table.tableName,
      action: row.action,
      importData: row.table.hasData && row.importData,
    }));
}

export function buildOgPackageProductionReviewSummary(targetSchema: string, plans: OgPackageImportTablePlan[], tables: OgPackageInspectTable[]): string {
  const tableMap = new Map(tables.map((t) => [t.tableName, t]));
  const lines = [`-- Import OG Data Package (.ogpkg) into schema "${targetSchema}"`];
  for (const plan of plans) {
    const meta = tableMap.get(plan.tableName);
    const rowInfo = plan.importData && meta ? ` (${meta.rowCount.toLocaleString()} rows)` : "";
    const verb = plan.action === "create" ? "CREATE TABLE" : plan.action === "recreate" ? "DROP TABLE CASCADE + CREATE TABLE" : plan.action === "truncate" ? "TRUNCATE TABLE + INSERT" : "INSERT (APPEND)";
    lines.push(`-- ${verb} "${targetSchema}"."${plan.tableName}"${rowInfo}`);
  }
  return lines.join("\n");
}
