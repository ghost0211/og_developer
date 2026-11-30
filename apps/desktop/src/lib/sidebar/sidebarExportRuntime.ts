import type { TreeNode } from "@/types/database";

export interface SidebarDatabaseExportSource {
  connectionId: string;
  database: string;
  schema?: string;
  tableName?: string;
  tableNames?: string[];
  allDatabases?: boolean;
  format?: "sql" | "ogpkg";
}

export interface SidebarOgPackageImportSource {
  connectionId: string;
  database: string;
  schema?: string;
}

export function ogPackageImportSourceForNode(node: TreeNode): SidebarOgPackageImportSource | null {
  if (!node.connectionId || !node.database) return null;
  return {
    connectionId: node.connectionId,
    database: node.database,
    schema: node.schema,
  };
}

export function ogPackageExportSourceForTargets(activeNode: TreeNode, treeNodes: readonly TreeNode[], selectedNodeIds: readonly string[]): SidebarDatabaseExportSource | null {
  if (!activeNode.connectionId || !activeNode.database) return null;
  if (activeNode.type !== "table") {
    const base = databaseExportSourceForNode(activeNode);
    return base ? { ...base, format: "ogpkg" } : null;
  }

  const sameScopeTable = (node: TreeNode): boolean => node.type === "table" && node.connectionId === activeNode.connectionId && node.database === activeNode.database && (node.schema ?? "") === (activeNode.schema ?? "");

  const selected = new Set(selectedNodeIds);
  const matched: string[] = [];
  let includesActive = false;
  const visit = (nodes: readonly TreeNode[]) => {
    for (const node of nodes) {
      if (selected.has(node.id) && sameScopeTable(node)) {
        matched.push(node.label);
        if (node.id === activeNode.id) includesActive = true;
      }
      if (node.children) visit(node.children);
      if (node.hiddenChildren) visit(node.hiddenChildren);
    }
  };
  visit(treeNodes);

  if (matched.length > 1 && includesActive) {
    return {
      connectionId: activeNode.connectionId,
      database: activeNode.database,
      schema: activeNode.schema,
      tableNames: matched,
      format: "ogpkg",
    };
  }
  return {
    connectionId: activeNode.connectionId,
    database: activeNode.database,
    schema: activeNode.schema,
    tableName: activeNode.label,
    format: "ogpkg",
  };
}

export function databaseExportSourceForNode(node: TreeNode): SidebarDatabaseExportSource | null {
  if (!node.connectionId || !node.database) return null;
  const objectNode = node.type === "table" || node.type === "view" || node.type === "materialized_view";
  return {
    connectionId: node.connectionId,
    database: node.database,
    schema: node.type === "schema" || objectNode ? node.schema : undefined,
    tableName: objectNode ? node.label : undefined,
  };
}

export function allDatabasesExportSourceForNode(node: TreeNode): SidebarDatabaseExportSource | null {
  if (node.type !== "connection" || !node.connectionId) return null;
  return { connectionId: node.connectionId, database: "", allDatabases: true };
}

export function sidebarStructureExportTargets(activeNode: TreeNode, treeNodes: readonly TreeNode[], selectedNodeIds: readonly string[]): Array<TreeNode & { connectionId: string; database: string }> {
  const canExport = (node: TreeNode): node is TreeNode & { connectionId: string; database: string } => (node.type === "table" || node.type === "view" || node.type === "materialized_view") && !!node.connectionId && !!node.database;
  if (!canExport(activeNode)) return [];

  const selected = new Set(selectedNodeIds);
  const targets: Array<TreeNode & { connectionId: string; database: string }> = [];
  const visit = (nodes: readonly TreeNode[]) => {
    for (const node of nodes) {
      if (selected.has(node.id) && canExport(node)) targets.push(node);
      if (node.children) visit(node.children);
      if (node.hiddenChildren) visit(node.hiddenChildren);
    }
  };
  visit(treeNodes);
  return targets.length > 1 && targets.some((node) => node.id === activeNode.id) ? targets : [activeNode];
}
