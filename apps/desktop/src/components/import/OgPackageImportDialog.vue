<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Input } from "@/components/ui/input";
import PasswordInput from "@/components/ui/PasswordInput.vue";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import DatabaseIcon from "@/components/icons/DatabaseIcon.vue";
import ConnectionGroupBadge from "@/components/connection/ConnectionGroupBadge.vue";
import { useConnectionStore } from "@/stores/connectionStore";
import { useToast } from "@/composables/useToast";
import { databaseOptionsForConnection } from "@/composables/useDatabaseOptions";
import { isSchemaAware } from "@/lib/database/databaseFeatureSupport";
import { isTauriRuntime } from "@/lib/backend/tauriRuntime";
import { executeWithProductionContextGuard } from "@/lib/database/productionExecutionGuard";
import { formatDataTransferDuration } from "@/composables/useExportTracker";
import * as api from "@/lib/backend/api";
import type { OgPackageImportProgress, OgPackageInspectResult, OgPackageTableAction } from "@/lib/backend/api";
import {
  applyGlobalExistingStrategy,
  availableActionsForTable,
  buildInitialTablePlanRows,
  buildOgPackageImportPlans,
  buildOgPackageProductionReviewSummary,
  generateOgPackageImportId,
  isInvalidPasswordError,
  type ExistingTableStrategy,
  type OgPackageTablePlanRow,
} from "@/lib/import/ogPackageImport";
import { AlertTriangle, CheckCircle2, CheckSquare, FolderOpen, Loader2, Lock, Package, Search, ShieldAlert, Square, Upload, X, XCircle } from "@lucide/vue";

const { t } = useI18n();
const { toast } = useToast();
const store = useConnectionStore();
const open = defineModel<boolean>("open", { default: false });

const props = defineProps<{
  prefillConnectionId?: string;
  prefillDatabase?: string;
  prefillSchema?: string;
}>();

const emit = defineEmits<{
  imported: [payload: { connectionId: string; database: string; schema: string }];
}>();

// Target selection
const connectionId = ref("");
const database = ref("");
const databases = ref<string[]>([]);
const schema = ref("");
const schemas = ref<string[]>([]);
const loadingTargetMeta = ref(false);
const skipConnectionWatch = ref(false);

// Package file & inspect state
const filePath = ref("");
const displayFileName = ref("");
const webUploadedFilePath = ref("");
const webFileInputRef = ref<HTMLInputElement | null>(null);
const uploadingFile = ref(false);
const inspecting = ref(false);
const inspectError = ref("");
const inspectResult = ref<OgPackageInspectResult | null>(null);
const unlockPassword = ref("");
const unlockedPassword = ref("");
const passwordError = ref("");

// Import plan configuration
const existingStrategy = ref<ExistingTableStrategy>("append");
const onConflictDoNothing = ref(false);
const createSchemaIfMissing = ref(true);
const continueOnError = ref(true);
const tableFilter = ref("");
const planRows = ref<OgPackageTablePlanRow[]>([]);

// Execution state
const isImporting = ref(false);
const importId = ref("");
const importProgress = ref<OgPackageImportProgress | null>(null);
const importError = ref<string | null>(null);
const importStartedAt = ref<number | null>(null);
const importFinishedAt = ref<number | null>(null);
const currentTime = ref(Date.now());

let elapsedTimer: ReturnType<typeof setInterval> | undefined;
onMounted(() => {
  elapsedTimer = setInterval(() => {
    currentTime.value = Date.now();
  }, 1000);
});
onBeforeUnmount(() => {
  if (elapsedTimer) clearInterval(elapsedTimer);
  void releaseWebUploadIfNeeded();
});

const sqlConnections = computed(() => store.connections.filter((c) => !["redis", "mongodb", "elasticsearch", "easysearch", "qdrant", "milvus", "weaviate", "chromadb", "etcd", "zookeeper", "mq", "nacos"].includes(c.db_type)));

const selectedConnection = computed(() => (connectionId.value ? store.getConfig(connectionId.value) : undefined));
const isTargetReadOnly = computed(() => !!selectedConnection.value?.read_only);

const compatibilityMismatch = computed(() => {
  const src = inspectResult.value?.sourceCompatibility?.trim().toUpperCase();
  const dst = inspectResult.value?.targetCompatibility?.trim().toUpperCase();
  return !!src && !!dst && src !== dst;
});

const filteredPlanRows = computed(() => {
  const q = tableFilter.value.trim().toLowerCase();
  if (!q) return planRows.value;
  return planRows.value.filter((row) => row.table.tableName.toLowerCase().includes(q));
});

const activePlans = computed(() => buildOgPackageImportPlans(planRows.value));

const hasAppendAction = computed(() => activePlans.value.some((p) => p.action === "append"));

const selectedRowsCount = computed(() => {
  const activeNames = new Set(activePlans.value.filter((p) => p.importData).map((p) => p.tableName));
  return planRows.value.reduce((sum, row) => (activeNames.has(row.table.tableName) ? sum + row.table.rowCount : sum), 0);
});

const summaryCounts = computed(() => {
  let createCount = 0;
  let existingCount = 0;
  for (const row of planRows.value) {
    if (row.table.existsInTarget) existingCount += 1;
    else if (row.table.hasStructure) createCount += 1;
  }
  return { createCount, existingCount };
});

const canStartImport = computed(() => {
  if (isImporting.value || inspecting.value || uploadingFile.value) return false;
  if (!connectionId.value || !database.value || !schema.value) return false;
  if (isTargetReadOnly.value) return false;
  if (!filePath.value || !inspectResult.value || inspectResult.value.locked) return false;
  return activePlans.value.length > 0;
});

const isTerminalImport = computed(() => {
  const phase = importProgress.value?.phase;
  return phase === "done" || phase === "error" || phase === "cancelled";
});

const showProgressView = computed(() => isImporting.value || !!importProgress.value || !!importError.value);

const importProgressPercent = computed(() => {
  const p = importProgress.value;
  if (!p) return 0;
  if (p.phase === "done") return 100;
  if (p.totalRows > 0) {
    return Math.min(99, Math.round((p.rowsImported / p.totalRows) * 100));
  }
  if (p.totalTables > 0) {
    return Math.min(99, Math.round((p.tableIndex / p.totalTables) * 100));
  }
  return 0;
});

const importElapsedText = computed(() => {
  if (importStartedAt.value === null) return "";
  return formatDataTransferDuration((importFinishedAt.value ?? currentTime.value) - importStartedAt.value);
});

const phaseLabel = computed(() => {
  const phase = importProgress.value?.phase;
  if (!phase) return t("ogPackage.phasePreparing");
  const keyMap: Record<string, string> = {
    preparing: "ogPackage.phasePreparing",
    structure: "ogPackage.phaseStructure",
    data: "ogPackage.phaseData",
    postData: "ogPackage.phasePostData",
    done: "ogPackage.phaseDone",
    error: "ogPackage.phaseError",
    cancelled: "ogPackage.phaseCancelled",
  };
  return t(keyMap[phase] ?? "ogPackage.phasePreparing");
});

const failedTableCount = computed(() => (importProgress.value?.tableResults ?? []).filter((r) => r.status === "error").length);

function connectionIconType(connId: string) {
  const config = store.getConfig(connId);
  return config?.driver_profile || config?.db_type || "opengauss";
}

function fileNameFromPath(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

function formatExportedAt(iso?: string): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return date.toLocaleString();
}

function actionLabel(action: OgPackageTableAction): string {
  const map: Record<OgPackageTableAction, string> = {
    create: t("ogPackage.actionCreate"),
    append: t("ogPackage.actionAppend"),
    truncate: t("ogPackage.actionTruncate"),
    recreate: t("ogPackage.actionRecreate"),
    skip: t("ogPackage.actionSkip"),
  };
  return map[action];
}

async function releaseWebUploadIfNeeded() {
  if (webUploadedFilePath.value) {
    const pathToRelease = webUploadedFilePath.value;
    webUploadedFilePath.value = "";
    await api.releaseOgPackageUpload(pathToRelease);
  }
}

async function loadDatabases(connId: string, preferredDb = "") {
  if (!connId) return;
  loadingTargetMeta.value = true;
  try {
    await store.ensureConnected(connId);
    const dbs = await api.listDatabases(connId);
    const names = databaseOptionsForConnection(
      dbs.map((d) => d.name),
      store.getConfig(connId),
    );
    databases.value = names;
    if (preferredDb && names.includes(preferredDb)) {
      database.value = preferredDb;
    } else if (names.length === 1) {
      database.value = names[0]!;
    } else {
      database.value = "";
    }
    schemas.value = [];
    schema.value = "";
  } catch {
    databases.value = [];
  } finally {
    loadingTargetMeta.value = false;
  }
}

async function loadSchemas(preferredSchema = "") {
  if (!connectionId.value || !database.value) return;
  const config = store.getConfig(connectionId.value);
  if (!isSchemaAware(config?.db_type)) {
    schemas.value = [];
    schema.value = database.value;
    return;
  }
  try {
    const schemaList = await api.listSchemas(connectionId.value, database.value);
    schemas.value = schemaList;
    schema.value = preferredSchema && schemaList.includes(preferredSchema) ? preferredSchema : schemaList.includes("public") ? "public" : (schemaList[0] ?? "");
  } catch {
    schemas.value = [];
    schema.value = "";
  }
}

async function runInspect(passwordAttempt?: string) {
  if (!filePath.value) return;
  inspecting.value = true;
  inspectError.value = "";
  passwordError.value = "";
  const effectivePassword = passwordAttempt !== undefined ? passwordAttempt : unlockedPassword.value || undefined;

  try {
    const res = await api.inspectOgPackage({
      filePath: filePath.value,
      password: effectivePassword || undefined,
      connectionId: connectionId.value || undefined,
      database: database.value || undefined,
      targetSchema: schema.value || undefined,
    });
    inspectResult.value = res;
    if (!res.locked) {
      if (effectivePassword) {
        unlockedPassword.value = effectivePassword;
      }
      planRows.value = buildInitialTablePlanRows(res.tables, existingStrategy.value);
    } else {
      planRows.value = [];
    }
  } catch (err: any) {
    if (isInvalidPasswordError(err)) {
      passwordError.value = t("ogPackage.invalidPassword");
    } else {
      inspectError.value = err?.message || String(err);
      inspectResult.value = null;
      planRows.value = [];
    }
  } finally {
    inspecting.value = false;
  }
}

async function choosePackageFile() {
  if (isTauriRuntime()) {
    try {
      const { open: openDialog } = await import("@tauri-apps/plugin-dialog");
      const selected = await openDialog({
        multiple: false,
        filters: [{ name: "OG Data Package", extensions: ["ogpkg"] }],
      });
      if (!selected || Array.isArray(selected)) return;
      filePath.value = selected;
      displayFileName.value = fileNameFromPath(selected);
      unlockPassword.value = "";
      unlockedPassword.value = "";
      passwordError.value = "";
      inspectResult.value = null;
      planRows.value = [];
      await runInspect();
    } catch (e: any) {
      toast(e?.message || String(e), 5000);
    }
  } else {
    webFileInputRef.value?.click();
  }
}

async function onWebFileSelected(event: Event) {
  const input = event.target as HTMLInputElement;
  const file = input.files?.[0];
  input.value = "";
  if (!file) return;

  uploadingFile.value = true;
  inspectError.value = "";
  try {
    await releaseWebUploadIfNeeded();
    const uploaded = await api.uploadOgPackageFile(file);
    webUploadedFilePath.value = uploaded.filePath;
    filePath.value = uploaded.filePath;
    displayFileName.value = file.name;
    unlockPassword.value = "";
    unlockedPassword.value = "";
    passwordError.value = "";
    inspectResult.value = null;
    planRows.value = [];
    await runInspect();
  } catch (e: any) {
    inspectError.value = e?.message || String(e);
  } finally {
    uploadingFile.value = false;
  }
}

async function unlockPackage() {
  if (!unlockPassword.value.trim()) {
    passwordError.value = t("ogPackage.passwordRequired");
    return;
  }
  await runInspect(unlockPassword.value.trim());
}

function onExistingStrategyChange(value: string) {
  existingStrategy.value = value as ExistingTableStrategy;
  planRows.value = applyGlobalExistingStrategy(planRows.value, existingStrategy.value);
}

function toggleRowSelected(row: OgPackageTablePlanRow) {
  if (!row.table.existsInTarget && !row.table.hasStructure) return;
  const nextSelected = !row.selected;
  row.selected = nextSelected;
  if (nextSelected && row.action === "skip") {
    row.action = row.table.existsInTarget ? (existingStrategy.value === "skip" ? "append" : existingStrategy.value === "recreate" && !row.table.hasStructure ? "truncate" : existingStrategy.value) : "create";
    row.importData = row.table.hasData;
  } else if (!nextSelected) {
    row.importData = false;
  }
}

function updateRowAction(row: OgPackageTablePlanRow, value: string) {
  const action = value as OgPackageTableAction;
  row.action = action;
  if (action === "skip") {
    row.selected = false;
    row.importData = false;
  } else {
    row.selected = true;
    row.importData = row.table.hasData;
  }
}

function selectAllFiltered() {
  for (const row of filteredPlanRows.value) {
    if (!row.table.existsInTarget && !row.table.hasStructure) continue;
    row.selected = true;
    if (row.action === "skip") {
      row.action = row.table.existsInTarget ? (existingStrategy.value === "skip" ? "append" : existingStrategy.value === "recreate" && !row.table.hasStructure ? "truncate" : existingStrategy.value) : "create";
    }
    row.importData = row.table.hasData;
  }
}

function clearFiltered() {
  for (const row of filteredPlanRows.value) {
    row.selected = false;
    row.importData = false;
  }
}

async function startImport() {
  if (!canStartImport.value || !inspectResult.value) return;
  const plans = activePlans.value;
  if (plans.length === 0) return;

  const reviewText = buildOgPackageProductionReviewSummary(schema.value, plans, inspectResult.value.tables);

  await executeWithProductionContextGuard({
    connection: selectedConnection.value,
    database: database.value,
    reviewText,
    source: "og-package-import",
    execute: async () => {
      importId.value = generateOgPackageImportId();
      isImporting.value = true;
      importError.value = null;
      importStartedAt.value = Date.now();
      importFinishedAt.value = null;
      importProgress.value = {
        importId: importId.value,
        phase: "preparing",
        currentTable: "",
        tableIndex: 0,
        totalTables: plans.length,
        rowsImported: 0,
        totalRows: selectedRowsCount.value,
        tableResults: [],
      };

      const targetConnectionId = connectionId.value;
      const targetDatabase = database.value;
      const targetSchema = schema.value;

      try {
        const finalProgress = await api.importOgPackage(
          {
            importId: importId.value,
            filePath: filePath.value,
            password: unlockedPassword.value || undefined,
            connectionId: targetConnectionId,
            database: targetDatabase,
            targetSchema,
            createSchemaIfMissing: createSchemaIfMissing.value,
            onConflictDoNothing: onConflictDoNothing.value,
            continueOnError: continueOnError.value,
            tables: plans,
          },
          (progress) => {
            importProgress.value = { ...progress };
          },
        );
        importProgress.value = { ...finalProgress };
        importFinishedAt.value = Date.now();
        isImporting.value = false;

        if (finalProgress.phase === "done") {
          const hasErrors = finalProgress.tableResults.some((r) => r.status === "error");
          toast(hasErrors ? t("ogPackage.importDoneWithErrors") : t("ogPackage.importSuccess"), 3500);
          emit("imported", { connectionId: targetConnectionId, database: targetDatabase, schema: targetSchema });
        } else if (finalProgress.phase === "cancelled") {
          toast(t("ogPackage.importCancelled"), 3000);
          emit("imported", { connectionId: targetConnectionId, database: targetDatabase, schema: targetSchema });
        }
      } catch (e: any) {
        importError.value = e?.message || String(e);
        importFinishedAt.value = Date.now();
        isImporting.value = false;
      }
    },
  });
}

async function cancelImport() {
  if (!importId.value) return;
  await api.cancelOgPackageImport(importId.value);
}

function resetImportExecution() {
  isImporting.value = false;
  importId.value = "";
  importProgress.value = null;
  importError.value = null;
  importStartedAt.value = null;
  importFinishedAt.value = null;
}

function resetAll() {
  resetImportExecution();
  connectionId.value = "";
  database.value = "";
  databases.value = [];
  schema.value = "";
  schemas.value = [];
  filePath.value = "";
  displayFileName.value = "";
  inspectError.value = "";
  inspectResult.value = null;
  unlockPassword.value = "";
  unlockedPassword.value = "";
  passwordError.value = "";
  existingStrategy.value = "append";
  onConflictDoNothing.value = false;
  createSchemaIfMissing.value = true;
  continueOnError.value = true;
  tableFilter.value = "";
  planRows.value = [];
}

watch(connectionId, (id) => {
  if (skipConnectionWatch.value) {
    skipConnectionWatch.value = false;
    return;
  }
  database.value = "";
  databases.value = [];
  schema.value = "";
  schemas.value = [];
  if (id) void loadDatabases(id);
});

watch(database, (db) => {
  schema.value = "";
  schemas.value = [];
  if (db) void loadSchemas(props.prefillSchema);
});

watch(schema, (nextSchema) => {
  if (nextSchema && filePath.value && inspectResult.value && !inspectResult.value.locked && !isImporting.value) {
    void runInspect();
  }
});

watch(
  open,
  async (val) => {
    if (val) {
      resetAll();
      if (props.prefillConnectionId) {
        skipConnectionWatch.value = true;
        connectionId.value = props.prefillConnectionId;
        await loadDatabases(props.prefillConnectionId, props.prefillDatabase);
        if (props.prefillDatabase) {
          database.value = props.prefillDatabase;
          await loadSchemas(props.prefillSchema);
        }
      }
    } else {
      await releaseWebUploadIfNeeded();
    }
  },
  { immediate: true },
);
</script>

<template>
  <Dialog v-model:open="open">
    <DialogContent class="sm:max-w-[740px] max-h-[86vh] flex flex-col overflow-hidden" @interact-outside.prevent>
      <DialogHeader>
        <DialogTitle class="flex items-center gap-2">
          <Package class="w-4 h-4 text-primary" />
          {{ t("ogPackage.importTitle") }}
        </DialogTitle>
      </DialogHeader>

      <input ref="webFileInputRef" type="file" accept=".ogpkg" class="hidden" @change="onWebFileSelected" />

      <div class="flex-1 min-h-0 overflow-auto space-y-4 py-2 pr-0.5">
        <!-- Configuration View -->
        <template v-if="!showProgressView">
          <!-- Target Connection / Database / Schema -->
          <div class="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
            <div class="space-y-1">
              <Label class="text-xs">{{ t("ogPackage.targetConnection") }}</Label>
              <Select :model-value="connectionId" @update:model-value="(v: any) => (connectionId = String(v))">
                <SelectTrigger class="h-8 text-xs">
                  <div class="flex items-center gap-1.5 min-w-0">
                    <DatabaseIcon v-if="connectionId" :db-type="connectionIconType(connectionId)" class="w-3.5 h-3.5 shrink-0" />
                    <SelectValue :placeholder="t('diff.selectConnection')" />
                  </div>
                </SelectTrigger>
                <SelectContent position="popper" align="start">
                  <SelectItem v-for="c in sqlConnections" :key="c.id" :value="c.id">
                    <div class="flex min-w-0 items-center gap-2">
                      <DatabaseIcon :db-type="c.driver_profile || c.db_type" class="w-3.5 h-3.5 shrink-0" />
                      <ConnectionGroupBadge :connection-id="c.id" />
                      <span class="min-w-0 flex-1 truncate">{{ c.name }}</span>
                    </div>
                  </SelectItem>
                </SelectContent>
              </Select>
            </div>

            <div class="space-y-1">
              <Label class="text-xs">{{ t("ogPackage.targetDatabase") }}</Label>
              <Select :model-value="database" :disabled="!databases.length || loadingTargetMeta" @update:model-value="(v: any) => (database = String(v))">
                <SelectTrigger class="h-8 text-xs">
                  <SelectValue :placeholder="t('diff.selectDatabase')" />
                </SelectTrigger>
                <SelectContent position="popper" align="start">
                  <SelectItem v-for="db in databases" :key="db" :value="db">{{ db }}</SelectItem>
                </SelectContent>
              </Select>
            </div>

            <div class="space-y-1">
              <Label class="text-xs">{{ t("ogPackage.targetSchema") }}</Label>
              <Select v-if="schemas.length" :model-value="schema" @update:model-value="(v: any) => (schema = String(v))">
                <SelectTrigger class="h-8 text-xs">
                  <SelectValue :placeholder="t('diff.selectSchema')" />
                </SelectTrigger>
                <SelectContent position="popper" align="start">
                  <SelectItem v-for="s in schemas" :key="s" :value="s">{{ s }}</SelectItem>
                </SelectContent>
              </Select>
              <Input v-else v-model="schema" class="h-8 text-xs" :disabled="!database" :placeholder="t('diff.selectSchema')" />
            </div>
          </div>

          <!-- Read-only warning -->
          <div v-if="isTargetReadOnly" class="flex items-center gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive">
            <ShieldAlert class="w-4 h-4 shrink-0" />
            <span>{{ t("ogPackage.readOnlyBlocked") }}</span>
          </div>

          <!-- Package File Selector -->
          <div class="space-y-1.5">
            <Label class="text-xs">{{ t("ogPackage.packageFile") }}</Label>
            <div class="flex items-center gap-2">
              <div class="flex-1 min-w-0 flex items-center gap-2 h-8 px-2.5 rounded-md border border-border bg-muted/20 text-xs">
                <Package class="w-3.5 h-3.5 text-primary shrink-0" />
                <span v-if="displayFileName" class="truncate font-medium" :title="filePath">{{ displayFileName }}</span>
                <span v-else class="text-muted-foreground">{{ t("ogPackage.noFileSelected") }}</span>
              </div>
              <Button variant="outline" size="sm" class="h-8 text-xs shrink-0" :disabled="uploadingFile || inspecting" @click="choosePackageFile">
                <Loader2 v-if="uploadingFile || inspecting" class="w-3.5 h-3.5 mr-1.5 animate-spin" />
                <FolderOpen v-else class="w-3.5 h-3.5 mr-1.5" />
                {{ filePath ? t("ogPackage.changeFile") : t("ogPackage.chooseFile") }}
              </Button>
            </div>
            <p v-if="inspectError" class="text-xs text-destructive">{{ inspectError }}</p>
          </div>

          <!-- Encrypted Package Unlock Card -->
          <div v-if="inspectResult?.locked" class="rounded-md border border-amber-500/40 bg-amber-500/5 p-3.5 space-y-2.5">
            <div class="flex items-center gap-2 text-xs font-medium text-amber-700 dark:text-amber-400">
              <Lock class="w-4 h-4 shrink-0" />
              <span>{{ t("ogPackage.lockedTitle") }}</span>
            </div>
            <p class="text-xs text-muted-foreground">{{ t("ogPackage.lockedDesc") }}</p>
            <div class="flex items-center gap-2">
              <PasswordInput v-model="unlockPassword" class="flex-1" input-class="h-8 text-xs" autocomplete="off" :placeholder="t('ogPackage.enterPasswordPlaceholder')" @keydown.enter="unlockPackage" />
              <Button size="sm" class="h-8 text-xs" :disabled="inspecting" @click="unlockPackage">
                <Loader2 v-if="inspecting" class="w-3.5 h-3.5 mr-1.5 animate-spin" />
                {{ t("ogPackage.unlock") }}
              </Button>
            </div>
            <p v-if="passwordError" class="text-xs text-destructive font-medium">{{ passwordError }}</p>
          </div>

          <!-- Unlocked Package Details & Smart Table Plan -->
          <template v-if="inspectResult && !inspectResult.locked">
            <!-- Package Metadata Strip -->
            <div class="rounded-md border border-border/70 bg-muted/20 px-3 py-2 flex flex-wrap items-center gap-x-4 gap-y-1 text-xs">
              <span class="flex items-center gap-1 font-medium">
                <Lock v-if="inspectResult.encrypted" class="w-3.5 h-3.5 text-amber-600 dark:text-amber-400" />
                {{ inspectResult.sourceDatabaseType || "Database" }}
                <span v-if="inspectResult.sourceCompatibility" class="rounded bg-muted px-1.5 py-0.5 text-[10px] font-mono">{{ inspectResult.sourceCompatibility }}</span>
              </span>
              <span v-if="inspectResult.sourceDatabase" class="text-muted-foreground">
                {{ t("ogPackage.sourceLabel") }}:
                <span class="text-foreground font-mono"
                  >{{ inspectResult.sourceDatabase }}<template v-if="inspectResult.sourceSchema">.{{ inspectResult.sourceSchema }}</template></span
                >
              </span>
              <span class="text-muted-foreground">
                {{ t("ogPackage.tablesAndRows", { tables: inspectResult.tables.length, rows: inspectResult.totalRows.toLocaleString() }) }}
              </span>
              <span v-if="inspectResult.exportedAt" class="text-muted-foreground ml-auto text-[11px]">
                {{ formatExportedAt(inspectResult.exportedAt) }}
              </span>
            </div>

            <!-- Compatibility mismatch notice -->
            <div v-if="compatibilityMismatch" class="flex items-start gap-2 rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs text-amber-800 dark:text-amber-300">
              <AlertTriangle class="w-4 h-4 shrink-0 mt-0.5" />
              <span>{{ t("ogPackage.compatibilityMismatch", { source: inspectResult.sourceCompatibility, target: inspectResult.targetCompatibility }) }}</span>
            </div>

            <!-- Global Conflict Strategy & Options -->
            <div class="rounded-md border border-border/60 p-3 space-y-2.5">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2">
                  <Label class="text-xs whitespace-nowrap">{{ t("ogPackage.existingStrategyLabel") }}</Label>
                  <Select :model-value="existingStrategy" @update:model-value="(v: any) => onExistingStrategyChange(String(v))">
                    <SelectTrigger class="h-7 w-48 text-xs">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent position="popper" align="start">
                      <SelectItem value="append">{{ t("ogPackage.strategyAppend") }}</SelectItem>
                      <SelectItem value="truncate">{{ t("ogPackage.strategyTruncate") }}</SelectItem>
                      <SelectItem value="recreate" :disabled="!inspectResult.includeStructure">{{ t("ogPackage.strategyRecreate") }}</SelectItem>
                      <SelectItem value="skip">{{ t("ogPackage.strategySkip") }}</SelectItem>
                    </SelectContent>
                  </Select>
                </div>
                <div class="text-[11px] text-muted-foreground">
                  {{ t("ogPackage.planSummary", { create: summaryCounts.createCount, existing: summaryCounts.existingCount, selected: activePlans.length }) }}
                </div>
              </div>

              <div class="flex flex-wrap items-center gap-x-4 gap-y-1.5 text-xs">
                <div v-if="hasAppendAction" class="flex items-center gap-1.5 cursor-pointer" @click="onConflictDoNothing = !onConflictDoNothing">
                  <CheckSquare v-if="onConflictDoNothing" class="w-3.5 h-3.5 text-primary shrink-0" />
                  <Square v-else class="w-3.5 h-3.5 text-muted-foreground/40 shrink-0" />
                  <span>{{ t("ogPackage.onConflictDoNothing") }}</span>
                </div>
                <div class="flex items-center gap-1.5 cursor-pointer" @click="createSchemaIfMissing = !createSchemaIfMissing">
                  <CheckSquare v-if="createSchemaIfMissing" class="w-3.5 h-3.5 text-primary shrink-0" />
                  <Square v-else class="w-3.5 h-3.5 text-muted-foreground/40 shrink-0" />
                  <span>{{ t("ogPackage.createSchemaIfMissing") }}</span>
                </div>
                <div class="flex items-center gap-1.5 cursor-pointer" @click="continueOnError = !continueOnError">
                  <CheckSquare v-if="continueOnError" class="w-3.5 h-3.5 text-primary shrink-0" />
                  <Square v-else class="w-3.5 h-3.5 text-muted-foreground/40 shrink-0" />
                  <span>{{ t("ogPackage.continueOnError") }}</span>
                </div>
              </div>
            </div>

            <!-- Table Plan List -->
            <div class="rounded-md border border-border/60 overflow-hidden">
              <div class="flex items-center justify-between gap-2 px-2.5 py-2 border-b border-border/60 bg-muted/20">
                <div class="relative flex-1 max-w-xs">
                  <Search class="absolute left-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
                  <Input v-model="tableFilter" class="h-7 pl-7 text-xs" :placeholder="t('databaseExport.filterTables')" />
                </div>
                <div class="flex items-center gap-1.5">
                  <Button variant="outline" size="sm" class="h-7 px-2 text-xs" @click="selectAllFiltered">{{ t("databaseExport.selectAllTables") }}</Button>
                  <Button variant="outline" size="sm" class="h-7 px-2 text-xs" @click="clearFiltered">{{ t("databaseExport.clearTables") }}</Button>
                </div>
              </div>

              <div class="max-h-60 overflow-auto divide-y divide-border/40">
                <div v-for="row in filteredPlanRows" :key="row.table.tableName" class="flex items-center gap-2.5 px-2.5 py-1.5 text-xs hover:bg-muted/30">
                  <button type="button" class="shrink-0" :disabled="!row.table.existsInTarget && !row.table.hasStructure" @click="toggleRowSelected(row)">
                    <CheckSquare v-if="row.selected && row.action !== 'skip'" class="w-3.5 h-3.5 text-primary" />
                    <Square v-else class="w-3.5 h-3.5 text-muted-foreground/40" />
                  </button>

                  <div class="min-w-0 flex-1">
                    <div class="flex items-center gap-1.5">
                      <span class="font-mono truncate">{{ row.table.tableName }}</span>
                      <span v-if="row.table.hasStructure" class="rounded bg-muted px-1 py-0.2 text-[10px] text-muted-foreground">DDL</span>
                      <span v-if="row.table.hasData" class="rounded bg-muted px-1 py-0.2 text-[10px] text-muted-foreground">{{ t("ogPackage.dataTag") }}</span>
                    </div>
                  </div>

                  <span class="text-[11px] text-muted-foreground tabular-nums shrink-0 w-20 text-right"> {{ row.table.rowCount.toLocaleString() }} {{ t("ogPackage.rowsUnit") }} </span>

                  <span
                    class="rounded-full px-2 py-0.5 text-[10px] font-medium shrink-0"
                    :class="row.table.existsInTarget ? 'bg-blue-500/10 text-blue-700 dark:text-blue-400' : row.table.hasStructure ? 'bg-emerald-500/10 text-emerald-700 dark:text-emerald-400' : 'bg-amber-500/10 text-amber-700 dark:text-amber-400'"
                  >
                    {{ row.table.existsInTarget ? t("ogPackage.statusExists") : row.table.hasStructure ? t("ogPackage.statusAutoCreate") : t("ogPackage.statusMissingStructure") }}
                  </span>

                  <Select :model-value="row.action" @update:model-value="(v: any) => updateRowAction(row, String(v))">
                    <SelectTrigger class="h-7 w-32 text-xs shrink-0">
                      <SelectValue>{{ actionLabel(row.action) }}</SelectValue>
                    </SelectTrigger>
                    <SelectContent position="popper" align="end">
                      <SelectItem v-for="act in availableActionsForTable(row.table)" :key="act" :value="act">
                        {{ actionLabel(act) }}
                      </SelectItem>
                    </SelectContent>
                  </Select>
                </div>
              </div>
            </div>
          </template>
        </template>

        <!-- Progress & Summary View -->
        <div v-else class="space-y-3 py-2">
          <div class="flex items-center justify-between gap-2 text-xs">
            <div class="flex items-center gap-2 font-medium">
              <Loader2 v-if="isImporting" class="w-4 h-4 animate-spin text-primary" />
              <CheckCircle2 v-else-if="importProgress?.phase === 'done' && failedTableCount === 0" class="w-4 h-4 text-emerald-600" />
              <AlertTriangle v-else-if="importProgress?.phase === 'done' && failedTableCount > 0" class="w-4 h-4 text-amber-600" />
              <XCircle v-else class="w-4 h-4 text-destructive" />
              <span>{{ phaseLabel }}</span>
              <span v-if="importProgress?.currentTable && isImporting" class="font-mono text-muted-foreground">({{ importProgress.currentTable }})</span>
            </div>
            <span v-if="importElapsedText" class="text-muted-foreground tabular-nums">
              {{ t("exportProgress.elapsed", { duration: importElapsedText }) }}
            </span>
          </div>

          <div class="w-full bg-muted rounded-full h-2 overflow-hidden">
            <div
              class="h-full rounded-full transition-[width] duration-300"
              :class="importError || importProgress?.phase === 'error' ? 'bg-destructive' : importProgress?.phase === 'cancelled' ? 'bg-amber-500' : importProgress?.phase === 'done' ? 'bg-emerald-500' : 'bg-primary'"
              :style="{ width: `${importProgressPercent}%` }"
            />
          </div>

          <div v-if="importProgress" class="flex items-center justify-between text-xs text-muted-foreground tabular-nums">
            <span>{{ t("ogPackage.progressTables", { current: importProgress.tableIndex, total: importProgress.totalTables }) }}</span>
            <span>{{ t("ogPackage.progressRows", { imported: importProgress.rowsImported.toLocaleString(), total: importProgress.totalRows.toLocaleString() }) }}</span>
          </div>

          <div v-if="importError || importProgress?.error" class="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive">
            {{ importError || importProgress?.error }}
          </div>

          <!-- Per-table Results -->
          <div v-if="importProgress?.tableResults?.length" class="rounded-md border border-border/60 max-h-64 overflow-auto divide-y divide-border/40">
            <div v-for="res in importProgress.tableResults" :key="res.tableName" class="flex items-start justify-between gap-2 px-3 py-1.5 text-xs">
              <div class="min-w-0 flex-1 space-y-0.5">
                <div class="flex items-center gap-1.5">
                  <CheckCircle2 v-if="res.status === 'done'" class="w-3.5 h-3.5 text-emerald-600 shrink-0" />
                  <XCircle v-else-if="res.status === 'error'" class="w-3.5 h-3.5 text-destructive shrink-0" />
                  <Loader2 v-else-if="res.status === 'running'" class="w-3.5 h-3.5 animate-spin text-primary shrink-0" />
                  <span v-else class="w-3.5 h-3.5 inline-block rounded-full border border-border shrink-0" />
                  <span class="font-mono truncate">{{ res.tableName }}</span>
                  <span v-if="res.structureCreated" class="rounded bg-emerald-500/10 text-emerald-700 dark:text-emerald-400 px-1.5 py-0.2 text-[10px]">
                    {{ t("ogPackage.structureCreatedTag") }}
                  </span>
                </div>
                <p v-if="res.error" class="text-[11px] text-destructive pl-5 break-all">{{ res.error }}</p>
              </div>
              <span class="text-[11px] text-muted-foreground tabular-nums shrink-0"> {{ res.rowsImported.toLocaleString() }} {{ t("ogPackage.rowsUnit") }} </span>
            </div>
          </div>
        </div>
      </div>

      <DialogFooter>
        <template v-if="!showProgressView">
          <Button variant="outline" size="sm" @click="open = false">{{ t("transfer.cancel") }}</Button>
          <Button size="sm" :disabled="!canStartImport" @click="startImport">
            <Upload class="w-3.5 h-3.5 mr-1.5" />
            {{ t("ogPackage.startImport", { count: activePlans.length }) }}
          </Button>
        </template>
        <template v-else-if="isImporting">
          <Button variant="destructive" size="sm" @click="cancelImport">
            <X class="w-3.5 h-3.5 mr-1.5" />
            {{ t("transfer.cancel") }}
          </Button>
        </template>
        <template v-else>
          <Button v-if="isTerminalImport" variant="outline" size="sm" @click="resetImportExecution">
            {{ t("ogPackage.backToConfig") }}
          </Button>
          <Button size="sm" @click="open = false">{{ t("common.close") }}</Button>
        </template>
      </DialogFooter>
    </DialogContent>
  </Dialog>
</template>
