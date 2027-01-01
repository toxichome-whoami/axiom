/*
 * Supabase Studio and Neon inspired multi-pane Table Editor, Schema Visualizer, and SQL Console.
 * Owned by: ui/pages
 * Key deps: lucide-react, ../api/client, ../types, ../components/ui/ConfirmDialog
 * Invariants: Single source of truth for active database and table; lock-free editing via right panel inspector; zero slop.
 * Architecture: Decomposed into modular domain hooks and view components matching ui/pages/storage pattern.
 */

import React, { useState, useMemo, useRef, useEffect } from "react";
import { ConfirmDialog } from "../components/ui/ConfirmDialog";
import { AlertDialog, showAlertDialog } from "../components/ui/AlertDialog";
import { SlideOver } from "../components/ui/SlideOver";
import { ColumnInfoApi } from "../types";
import { api } from "../api/client";
import { hasDatabaseAccess } from "../api/session";
import { mapSqlTypeToFormValue, exportTableData } from "./table/format";
import {
  InlineCellEditorPopover,
  InlineBooleanPopover,
  InlineNumberPopover,
  InlineJsonPopover,
  InlineTextPopover,
} from "./table/InlineCellEditorPopover";
import { InlineDateTimePickerPopover } from "./table/DateTimePickerPopovers";
import {
  ForeignKeyRecordPreviewPopover,
  ForeignKeyPickerModal,
} from "./table/ForeignKeyModals";
import { RowInspectorSlideOver } from "./table/RowInspectorSlideOver";
import { ColumnSlideOver } from "./table/ColumnSlideOver";
import { TableEditSlideOver } from "./table/TableEditSlideOver";
import { DeleteTableDialog } from "./table/DeleteTableDialog";
import { TableSidebar } from "./table/TableSidebar";
import { TableToolbar } from "./table/TableToolbar";
import { TableGridView } from "./table/TableGridView";
import { SchemaView } from "./table/SchemaView";
import { SqlConsoleView } from "./table/SqlConsoleView";
import { ColumnContextMenu } from "./table/ColumnContextMenu";
import { GridContextMenu, GridContextMenuState } from "./table/GridContextMenu";
import { SQL_KEYWORDS } from "./table/SqlCodeEditor";

// Domain Custom Hooks
import { useTableData } from "./table/useTableData";
import { useColumnResizer } from "./table/useColumnResizer";
import { useCellEditor } from "./table/useCellEditor";
import { useColumnOperations } from "./table/useColumnOperations";
import { useRowOperations } from "./table/useRowOperations";
import { useSqlConsole } from "./table/useSqlConsole";

export function getDbFromPath(pathname: string): string | null {
  if (!pathname.startsWith("/system/tables/")) return null;
  const seg = pathname.slice("/system/tables/".length).split("/")[0];
  if (!seg) return null;
  try {
    return decodeURIComponent(seg);
  } catch {
    return seg;
  }
}

export function TableEditor() {
  const [selectedDb, setSelectedDb] = useState<string>(() => {
    try {
      const pathDb = getDbFromPath(window.location.pathname);
      const urlParams = new URLSearchParams(window.location.search);
      return (
        pathDb ||
        urlParams.get("db") ||
        localStorage.getItem("axiom_selected_db") ||
        ""
      );
    } catch {
      return "";
    }
  });
  const [viewMode, setViewMode] = useState<"grid" | "schema" | "sql">(() => {
    try {
      const urlParams = new URLSearchParams(window.location.search);
      const v = urlParams.get("view");
      if (v === "grid" || v === "schema" || v === "sql") return v;
      const saved = localStorage.getItem("axiom_view_mode");
      if (saved === "grid" || saved === "schema" || saved === "sql")
        return saved;
    } catch {
      // Ignore
    }
    return "grid";
  });
  const [gridSubTab, setGridSubTab] = useState<"data" | "definition">(() => {
    try {
      const urlParams = new URLSearchParams(window.location.search);
      const tab = urlParams.get("subtab");
      if (tab === "data" || tab === "definition") return tab;
      const saved = localStorage.getItem("axiom_grid_subtab");
      if (saved === "data" || saved === "definition") return saved;
    } catch {
      // Ignore
    }
    return "data";
  });
  const [copiedKey, setCopiedKey] = useState<string | null>(null);

  // Sync viewMode and gridSubTab to URL search params and localStorage
  useEffect(() => {
    try {
      localStorage.setItem("axiom_view_mode", viewMode);
      localStorage.setItem("axiom_grid_subtab", gridSubTab);

      const url = new URL(window.location.href);
      let changed = false;
      if (url.searchParams.get("view") !== viewMode) {
        url.searchParams.set("view", viewMode);
        changed = true;
      }
      if (viewMode === "grid") {
        if (url.searchParams.get("subtab") !== gridSubTab) {
          url.searchParams.set("subtab", gridSubTab);
          changed = true;
        }
      } else {
        if (url.searchParams.has("subtab")) {
          url.searchParams.delete("subtab");
          changed = true;
        }
      }

      if (changed) {
        window.history.replaceState(null, "", url.pathname + url.search);
      }
    } catch {
      // Ignore
    }
  }, [viewMode, gridSubTab]);

  // Handle popstate for viewMode and gridSubTab
  useEffect(() => {
    const handlePopState = () => {
      try {
        const urlParams = new URLSearchParams(window.location.search);
        const v = urlParams.get("view");
        if (v === "grid" || v === "schema" || v === "sql") {
          setViewMode(v);
        }
        const tab = urlParams.get("subtab");
        if (tab === "data" || tab === "definition") {
          setGridSubTab(tab);
        }
      } catch {
        // Ignore
      }
    };
    window.addEventListener("popstate", handlePopState);
    return () => window.removeEventListener("popstate", handlePopState);
  }, []);

  // 1. Core Table & Schema Data Pipeline Hook
  const {
    databases,
    tables,
    selectedTable,
    setSelectedTable,
    isTablesLoading,
    hasMoreTables,
    isLoadingMoreTables,
    fetchMoreTables,
    tableSearch,
    setTableSearch,
    fetchTables,
    columns,
    foreignKeys,
    isSchemaLoading,
    allDbTablesSchema,
    setAllDbTablesSchema,
    schemaCacheRef,
    rows,
    setRows,
    isRowsLoading,
    rowsError,
    cursor,
    setCursor,
    cursorHistory,
    setCursorHistory,
    currentPage,
    setCurrentPage,
    hasNextPage,
    pageSize,
    setPageSize,
    filterCol,
    setFilterCol,
    filterOp,
    setFilterOp,
    filterVal,
    setFilterVal,
    activeFilter,
    setActiveFilter,
    sortCol,
    setSortCol,
    sortOrder,
    setSortOrder,
    activeSort,
    setActiveSort,
    loadTableData,
  } = useTableData({ selectedDb, setSelectedDb, viewMode });

  // 2. Column Resizer & Interactive Width Hook
  const {
    columnWidths,
    setColumnWidths,
    isColReadOnly,
    getColWidth,
    handleResizeStart,
  } = useColumnResizer({ selectedDb, selectedTable });

  // 3. Row Selection & CRUD Drawer Hook
  const {
    isDetailsOpen,
    setIsDetailsOpen,
    inspectorTab,
    setInspectorTab,
    selectedRowIndex,
    setSelectedRowIndex,
    selectedRowIndices,
    rowEditValues,
    setRowEditValues,
    isSavingRow,
    isInsertModeInPanel,
    setIsInsertModeInPanel,
    deleteRowTarget,
    setDeleteRowTarget,
    isDeleteBatchConfirmOpen,
    setIsDeleteBatchConfirmOpen,
    isBatchDeleting,
    handleSelectRow,
    handleToggleRowSelect,
    handleToggleAllRows,
    handleSaveRowEdit,
    handleInsertRowFromPanel,
    handleDeleteRow,
    handleDeleteSelectedRows,
  } = useRowOperations({
    selectedDb,
    selectedTable,
    columns,
    rows,
    setRows,
    cursorHistory,
    loadTableData,
  });

  // 4. Inline Cell Editor & Keyboard Navigation Hook
  const {
    selectedCell,
    setSelectedCell,
    editingCell,
    setEditingCell,
    expandedInlineCell,
    setExpandedInlineCell,
    fkPickerTarget,
    setFkPickerTarget,
    fkPreviewTarget,
    setFkPreviewTarget,
    handleStartCellEdit,
    handleSaveCellEdit,
    handleCommitCellEdit,
    handleSelectFkRecord,
  } = useCellEditor({
    selectedDb,
    selectedTable,
    columns,
    rows,
    setRows,
    foreignKeys,
    selectedRowIndex,
    setSelectedRowIndex,
    setRowEditValues,
    isColReadOnly,
    isDetailsOpen,
  });

  // 5. Column DDL Operations Hook (Add, Edit, Alter, Drop)
  const {
    isAddColumnOpen,
    setIsAddColumnOpen,
    editingColumn,
    setEditingColumn,
    isCreatingColumn,
    createColumnError,
    setCreateColumnError,
    newColName,
    setNewColName,
    newColType,
    setNewColType,
    newColIsArray,
    setNewColIsArray,
    newColDescription,
    setNewColDescription,
    newColDefault,
    setNewColDefault,
    newColNullable,
    setNewColNullable,
    newColIsUnique,
    setNewColIsUnique,
    newColIsPk,
    setNewColIsPk,
    newColCheck,
    setNewColCheck,
    newColFkSchema,
    setNewColFkSchema,
    newColFkTable,
    setNewColFkTable,
    newColFkColumn,
    setNewColFkColumn,
    newColFkOnUpdate,
    setNewColFkOnUpdate,
    newColFkOnDelete,
    setNewColFkOnDelete,
    isFkModalOpen,
    setIsFkModalOpen,
    draftFkSchema,
    setDraftFkSchema,
    draftFkTable,
    setDraftFkTable,
    draftFkColumn,
    setDraftFkColumn,
    draftFkPairs,
    setDraftFkPairs,
    draftFkOnUpdate,
    setDraftFkOnUpdate,
    draftFkOnDelete,
    setDraftFkOnDelete,
    isDiscardFkConfirmOpen,
    setIsDiscardFkConfirmOpen,
    handleSelectFkTargetTable,
    handleRequestCloseFkModal,
    deleteColumnTarget,
    setDeleteColumnTarget,
    isDeletingColumn,
    handleSaveColumn,
    handleDeleteColumn,
    resetColumnForm,
    openEditColumn,
    openAddColumn,
    hasColumnChanges,
  } = useColumnOperations({
    selectedDb,
    selectedTable,
    databases,
    schemaCacheRef,
    loadTableData,
  });

  // 6. SQL Console Runner Hook
  const {
    sqlQuery,
    setSqlQuery,
    isExecutingSql,
    sqlResult,
    sqlError,
    sqlDuration,
    chunkProgress,
    batchSummary,
    continueOnError,
    setContinueOnError,
    handleExecuteSql,
    handleCancelSql,
  } = useSqlConsole({
    selectedDb,
    onExecutionComplete: async (executedStatements) => {
      if (!selectedDb) return;

      // Check if executed statements contain DDL keywords (CREATE, DROP, ALTER, TRUNCATE, RENAME)
      const DDL_REGEX = /\b(CREATE|DROP|ALTER|TRUNCATE|RENAME)\b/i;
      const hasDdl = executedStatements.some((s) => DDL_REGEX.test(s));

      if (hasDdl) {
        const freshTables = await fetchTables(selectedDb);
        // If current selectedTable still exists in the refreshed catalog, reload its schema & data
        const currentStillExists =
          selectedTable && freshTables.some((t) => t.name === selectedTable);
        if (currentStillExists) {
          loadTableData({ reloadSchema: true });
        }
      } else {
        // Data mutations (INSERT, UPDATE, DELETE): refresh rows for active table
        const MUTATION_REGEX = /\b(INSERT|UPDATE|DELETE)\b/i;
        const hasMutation = executedStatements.some((s) =>
          MUTATION_REGEX.test(s),
        );
        if (hasMutation && selectedTable) {
          loadTableData({ reloadSchema: false });
        }
      }
    },
  });

  // User database & table PBAC permissions
  const canInsert = hasDatabaseAccess(selectedDb, "INSERT", selectedTable);
  const canUpdate = hasDatabaseAccess(selectedDb, "UPDATE", selectedTable);
  const canDelete = hasDatabaseAccess(selectedDb, "DELETE", selectedTable);
  const canDdl = hasDatabaseAccess(selectedDb, "DDL", selectedTable);

  // SQL Workspace Layout mode ('side-by-side' | 'stacked' | 'editor-only' | 'results-only')
  const [sqlLayoutMode, setSqlLayoutMode] = useState<
    "side-by-side" | "stacked" | "editor-only" | "results-only"
  >("side-by-side");

  // Format SQL keywords
  const handleFormatSql = () => {
    if (!sqlQuery.trim()) return;
    let formatted = sqlQuery;
    SQL_KEYWORDS.forEach((kw) => {
      const rx = new RegExp(`\\b${kw}\\b`, "gi");
      formatted = formatted.replace(rx, kw);
    });
    setSqlQuery(formatted);
  };

  // Column header dropdown menu state
  const [activeColumnMenu, setActiveColumnMenu] = useState<{
    col: ColumnInfoApi;
    rect: { top: number; left: number; width: number; height: number };
  } | null>(null);

  // Discard changes confirmation dialog states for Row Inspector, Column Editor, and Expand Cell Editor
  const [isDiscardRowConfirmOpen, setIsDiscardRowConfirmOpen] = useState(false);
  const [isDiscardColumnConfirmOpen, setIsDiscardColumnConfirmOpen] =
    useState(false);
  const [
    isDiscardExpandedCellConfirmOpen,
    setIsDiscardExpandedCellConfirmOpen,
  ] = useState(false);

  // Row and Cell Right-Click Context Menu state
  const [gridContextMenu, setGridContextMenu] =
    useState<GridContextMenuState | null>(null);

  // Schema view states & controls
  const [schemaSearchTerm, setSchemaSearchTerm] = useState("");
  const [schemaTransform, setSchemaTransform] = useState({
    x: 60,
    y: 60,
    scale: 0.95,
  });
  const [schemaAutoLayoutTrigger, setSchemaAutoLayoutTrigger] = useState(0);
  const [schemaResetViewTrigger, setSchemaResetViewTrigger] = useState(0);

  // Table Edit SlideOver state
  const [isTableEditOpen, setIsTableEditOpen] = useState(false);
  const [editingTableTarget, setEditingTableTarget] = useState<string>("");
  const [deleteTableTarget, setDeleteTableTarget] = useState<string | null>(
    null,
  );
  const [isDeletingTable, setIsDeletingTable] = useState(false);

  const handleDeleteTable = async (cascade: boolean) => {
    if (!selectedDb || !deleteTableTarget) return;
    setIsDeletingTable(true);
    try {
      const currentDb = databases.find((d) => d.alias === selectedDb);
      const engineType = currentDb?.engine?.toLowerCase() || "";
      const targetTable = deleteTableTarget;

      if (engineType.includes("mysql") || engineType.includes("mariadb")) {
        const escaped = `\`${targetTable.replace(/`/g, "``")}\``;
        if (cascade) {
          // Discover and drop all referencing foreign keys from child tables
          try {
            const fkQuery = `
              SELECT DISTINCT TABLE_NAME, CONSTRAINT_NAME
              FROM information_schema.KEY_COLUMN_USAGE
              WHERE REFERENCED_TABLE_NAME = '${targetTable.replace(/'/g, "''")}'
                AND TABLE_SCHEMA = DATABASE();
            `;
            const fkRes = await api.executeSqlQuery(selectedDb, fkQuery);
            if (fkRes?.rows && Array.isArray(fkRes.rows)) {
              for (const row of fkRes.rows) {
                const childTable =
                  (row.TABLE_NAME as string) || (row.table_name as string);
                const constraintName =
                  (row.CONSTRAINT_NAME as string) ||
                  (row.constraint_name as string);
                if (childTable && constraintName) {
                  const dropFkSql = `ALTER TABLE \`${childTable.replace(/`/g, "``")}\` DROP FOREIGN KEY \`${constraintName.replace(/`/g, "``")}\`;`;
                  await api
                    .executeSqlQuery(selectedDb, dropFkSql)
                    .catch(() => {});
                }
              }
            }
          } catch {
            // Ignore schema query error and attempt direct drop
          }
        }
        await api.executeSqlQuery(selectedDb, `DROP TABLE ${escaped};`);
      } else if (
        engineType.includes("mssql") ||
        engineType.includes("sqlserver")
      ) {
        const escaped = `[${targetTable.replace(/]/g, "]]")}]`;
        if (cascade) {
          // Discover and drop referencing foreign key constraints in SQL Server
          try {
            const fkQuery = `
              SELECT
                fk.name AS constraint_name,
                SCHEMA_NAME(t.schema_id) AS schema_name,
                t.name AS table_name
              FROM sys.foreign_keys fk
              INNER JOIN sys.tables t ON fk.parent_object_id = t.object_id
              WHERE fk.referenced_object_id = OBJECT_ID('${targetTable.replace(/'/g, "''")}');
            `;
            const fkRes = await api.executeSqlQuery(selectedDb, fkQuery);
            if (fkRes?.rows && Array.isArray(fkRes.rows)) {
              for (const row of fkRes.rows) {
                const schema =
                  (row.schema_name as string) ||
                  (row.SCHEMA_NAME as string) ||
                  "dbo";
                const tbl =
                  (row.table_name as string) || (row.TABLE_NAME as string);
                const cName =
                  (row.constraint_name as string) ||
                  (row.CONSTRAINT_NAME as string);
                if (tbl && cName) {
                  const dropFkSql = `ALTER TABLE [${schema.replace(/]/g, "]]")}].[${tbl.replace(/]/g, "]]")}] DROP CONSTRAINT [${cName.replace(/]/g, "]]")}];`;
                  await api
                    .executeSqlQuery(selectedDb, dropFkSql)
                    .catch(() => {});
                }
              }
            }
          } catch {
            // Ignore schema query error and attempt drop
          }
        }
        await api.executeSqlQuery(selectedDb, `DROP TABLE ${escaped};`);
      } else if (engineType.includes("oracle")) {
        const escaped = `"${targetTable.replace(/"/g, '""')}"`;
        if (cascade) {
          try {
            await api.executeSqlQuery(
              selectedDb,
              `DROP TABLE ${escaped} CASCADE CONSTRAINTS PURGE;`,
            );
          } catch (oracleErr) {
            const errStr = String(oracleErr);
            if (
              errStr.includes("ORA-00942") ||
              errStr.includes("does not exist")
            ) {
              await api.executeSqlQuery(
                selectedDb,
                `DROP TABLE ${targetTable.toUpperCase()} CASCADE CONSTRAINTS PURGE;`,
              );
            } else {
              throw oracleErr;
            }
          }
        } else {
          try {
            await api.executeSqlQuery(selectedDb, `DROP TABLE ${escaped};`);
          } catch (oracleErr) {
            const errStr = String(oracleErr);
            if (
              errStr.includes("ORA-00942") ||
              errStr.includes("does not exist")
            ) {
              await api.executeSqlQuery(
                selectedDb,
                `DROP TABLE ${targetTable.toUpperCase()};`,
              );
            } else {
              throw oracleErr;
            }
          }
        }
      } else if (
        engineType.includes("sqlite") ||
        engineType.includes("libsql")
      ) {
        const escaped = `"${targetTable.replace(/"/g, '""')}"`;
        if (cascade) {
          // Drop dependent views referencing this table if any exist
          try {
            const viewQuery = `
              SELECT name FROM sqlite_master
              WHERE type = 'view' AND sql LIKE '%${targetTable.replace(/'/g, "''")}';
            `;
            const viewRes = await api.executeSqlQuery(selectedDb, viewQuery);
            if (viewRes?.rows && Array.isArray(viewRes.rows)) {
              for (const row of viewRes.rows) {
                const viewName = (row.name as string) || (row.NAME as string);
                if (viewName) {
                  await api
                    .executeSqlQuery(
                      selectedDb,
                      `DROP VIEW IF EXISTS "${viewName.replace(/"/g, '""')}";`,
                    )
                    .catch(() => {});
                }
              }
            }
          } catch {
            // Ignore view drop error
          }
        }
        await api.executeSqlQuery(
          selectedDb,
          `DROP TABLE IF EXISTS ${escaped};`,
        );
      } else if (engineType.includes("clickhouse")) {
        const escaped = `"${targetTable.replace(/"/g, '""')}"`;
        await api.executeSqlQuery(
          selectedDb,
          `DROP TABLE IF EXISTS ${escaped};`,
        );
      } else {
        // PostgreSQL, CockroachDB, Snowflake, etc.
        const escaped = `"${targetTable.replace(/"/g, '""')}"`;
        const dropSql = cascade
          ? `DROP TABLE ${escaped} CASCADE;`
          : `DROP TABLE ${escaped};`;
        await api.executeSqlQuery(selectedDb, dropSql);
      }

      delete schemaCacheRef.current[`${selectedDb}:${deleteTableTarget}`];
      delete allDbTablesSchema[deleteTableTarget];
      const target = deleteTableTarget;
      setDeleteTableTarget(null);
      setIsTableEditOpen(false);
      setEditingTableTarget("");

      const freshTables = await fetchTables(selectedDb);

      if (selectedTable === target) {
        if (freshTables.length > 0) {
          setSelectedTable(freshTables[0].name);
        } else {
          setSelectedTable("");
          setRows([]);
        }
      }
    } catch (err) {
      showAlertDialog(
        err instanceof Error ? err.message : "Failed to delete table",
        "Failed to Delete Table",
      );
    } finally {
      setIsDeletingTable(false);
    }
  };

  // Full SQL DDL generator for Schema view Copy as SQL
  const fullSqlDdl = useMemo(() => {
    let ddl = "";
    tables.forEach((t) => {
      const tData = allDbTablesSchema[t.name] || {
        columns: [],
        foreign_keys: [],
      };
      ddl += `CREATE TABLE ${t.name} (\n`;
      const colLines = tData.columns.map((c) => {
        let line = `  ${c.name} ${c.type}`;
        if (c.primary_key) line += " PRIMARY KEY";
        if (!c.nullable) line += " NOT NULL";
        return line;
      });
      if (tData.foreign_keys && tData.foreign_keys.length > 0) {
        tData.foreign_keys.forEach((fk) => {
          colLines.push(
            `  CONSTRAINT fk_${fk.column} FOREIGN KEY (${fk.column}) REFERENCES ${fk.referenced_table} (${fk.referenced_column})`,
          );
        });
      }
      ddl += colLines.join(",\n") + "\n);\n\n";
    });
    return ddl.trim();
  }, [tables, allDbTablesSchema]);

  // Full Markdown Schema generator for Schema view Copy as Markdown
  const fullMarkdownSchema = useMemo(() => {
    let md = `# Database Schema: ${selectedDb || "public"}\n\n`;
    tables.forEach((t) => {
      const tData = allDbTablesSchema[t.name] || {
        columns: [],
        foreign_keys: [],
      };
      md += `## Table \`${t.name}\`\n\n`;
      md += `| Column | Type | Nullable | Primary Key | Default |\n`;
      md += `| :--- | :--- | :--- | :--- | :--- |\n`;
      tData.columns.forEach((c) => {
        md += `| \`${c.name}\` | \`${c.type}\` | ${c.nullable ? "Yes" : "No"} | ${c.primary_key ? "Yes" : "No"} | ${c.default_value ?? "-"} |\n`;
      });
      if (tData.foreign_keys && tData.foreign_keys.length > 0) {
        md += `\n**Foreign Keys:**\n\n`;
        tData.foreign_keys.forEach((fk) => {
          md += `- \`${fk.column}\` -> \`${fk.referenced_table}(${fk.referenced_column})\`\n`;
        });
      }
      md += `\n---\n\n`;
    });
    return md.trim();
  }, [selectedDb, tables, allDbTablesSchema]);

  const handleDownloadSvg = () => {
    try {
      const svgEl =
        document.querySelector("#axiom-schema-canvas svg") ||
        document.querySelector("svg");
      // Create a clean standalone SVG of the schema diagrams
      const schemaPlane = document.querySelector(
        ".origin-top-left",
      ) as HTMLElement | null;
      if (!schemaPlane) return;

      const serializer = new XMLSerializer();
      const svgElements = schemaPlane.querySelectorAll("svg");
      let combinedSvg = `<svg xmlns="http://www.w3.org/2000/svg" width="1920" height="1080" viewBox="0 0 1920 1080" style="background:#09090b;font-family:Satoshi,sans-serif;">`;
      combinedSvg += `<style>text { font-family: Satoshi, sans-serif; fill: #ffffff; }</style>`;
      svgElements.forEach((s) => {
        combinedSvg += serializer.serializeToString(s);
      });
      combinedSvg += `</svg>`;

      const blob = new Blob([combinedSvg], {
        type: "image/svg+xml;charset=utf-8",
      });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `${selectedDb || "schema"}-diagram.svg`;
      a.click();
      URL.revokeObjectURL(url);
      setCopiedKey("schema_svg");
      setTimeout(() => setCopiedKey(null), 2000);
    } catch (err) {
      console.error("Failed to export SVG:", err);
    }
  };

  const handleDownloadPng = () => {
    try {
      const schemaPlane = document.querySelector(
        ".origin-top-left",
      ) as HTMLElement | null;
      if (!schemaPlane) return;

      const canvas = document.createElement("canvas");
      canvas.width = 1920;
      canvas.height = 1080;
      const ctx = canvas.getContext("2d");
      if (!ctx) return;

      // Dark background
      ctx.fillStyle = "#09090b";
      ctx.fillRect(0, 0, canvas.width, canvas.height);

      // Serialize SVG
      const serializer = new XMLSerializer();
      const svgElements = schemaPlane.querySelectorAll("svg");
      let combinedSvg = `<svg xmlns="http://www.w3.org/2000/svg" width="1920" height="1080" viewBox="0 0 1920 1080" style="background:#09090b;font-family:Satoshi,sans-serif;">`;
      combinedSvg += `<style>text { font-family: Satoshi, sans-serif; fill: #ffffff; }</style>`;
      svgElements.forEach((s) => {
        combinedSvg += serializer.serializeToString(s);
      });
      combinedSvg += `</svg>`;

      const img = new Image();
      const svgBlob = new Blob([combinedSvg], {
        type: "image/svg+xml;charset=utf-8",
      });
      const url = URL.createObjectURL(svgBlob);
      img.onload = () => {
        ctx.drawImage(img, 0, 0);
        URL.revokeObjectURL(url);
        canvas.toBlob((pngBlob) => {
          if (!pngBlob) return;
          const pngUrl = URL.createObjectURL(pngBlob);
          const a = document.createElement("a");
          a.href = pngUrl;
          a.download = `${selectedDb || "schema"}-diagram.png`;
          a.click();
          URL.revokeObjectURL(pngUrl);
          setCopiedKey("schema_png");
          setTimeout(() => setCopiedKey(null), 2000);
        });
      };
      img.src = url;
    } catch (err) {
      console.error("Failed to export PNG:", err);
    }
  };

  const handleCopy = (text: string, key: string) => {
    navigator.clipboard.writeText(text);
    setCopiedKey(key);
    setTimeout(() => setCopiedKey(null), 2000);
  };

  const handleOpenReferencedTable = (
    targetTable: string,
    column?: string,
    value?: unknown,
  ) => {
    setFkPreviewTarget(null);
    setSelectedTable(targetTable);
    setSelectedRowIndex(0);
    setSelectedCell(null);
    setViewMode("grid");

    if (column && value !== undefined && value !== null && value !== "") {
      const parsedNum =
        typeof value === "number"
          ? value
          : !isNaN(Number(value)) && String(value).trim() !== ""
            ? Number(value)
            : null;
      const valToUse = parsedNum !== null ? parsedNum : value;
      setFilterCol(column);
      setFilterOp("eq");
      setFilterVal(String(value));
      setActiveFilter({ col: column, op: "eq", val: valToUse });
    } else {
      setActiveFilter(null);
      setFilterCol("");
      setFilterVal("");
    }
  };

  const activeRow = selectedRowIndex !== null ? rows[selectedRowIndex] : null;

  // Track if user has modified anything in Row Inspector (for disabling Save when untouched)
  const hasRowChanges = useMemo(() => {
    if (isInsertModeInPanel) {
      return Object.values(rowEditValues).some(
        (v) => v !== undefined && v !== "" && v !== null,
      );
    }
    if (!activeRow) return false;
    return columns.some((col) => {
      const current = rowEditValues[col.name];
      const original = activeRow[col.name];
      const normCur = current === undefined ? null : current;
      const normOrig = original === undefined ? null : original;
      return normCur !== normOrig;
    });
  }, [isInsertModeInPanel, activeRow, rowEditValues, columns]);

  // Track if user has modified anything in the Expanded Cell Editor
  const hasExpandedCellChanges = useMemo(() => {
    if (!expandedInlineCell) return false;
    if (expandedInlineCell.initialValue !== undefined) {
      return expandedInlineCell.value !== expandedInlineCell.initialValue;
    }
    const originalRow = rows[expandedInlineCell.rowIndex];
    if (!originalRow) return false;
    const originalVal = originalRow[expandedInlineCell.colName];
    const originalStr =
      originalVal === null || originalVal === undefined
        ? ""
        : typeof originalVal === "object"
          ? JSON.stringify(originalVal)
          : String(originalVal);
    return expandedInlineCell.value !== originalStr;
  }, [expandedInlineCell, rows]);

  const handleOpenInsertRow = () => {
    setSelectedRowIndex(null);
    setRowEditValues({});
    setIsInsertModeInPanel(true);
    setIsDetailsOpen(true);
  };

  return (
    <div className="flex flex-col lg:flex-row w-full h-full min-h-0 select-none font-sans overflow-hidden bg-[#0c0c0c]">
      {/* ─── PANE 1: LEFT NAVIGATOR ─── */}
      <TableSidebar
        databases={databases}
        selectedDb={selectedDb}
        onSelectDb={(alias) => setSelectedDb(alias)}
        tables={tables}
        selectedTable={selectedTable}
        onSelectTable={(tableName) => {
          setSelectedTable(tableName);
          setSelectedRowIndex(null);
          setIsInsertModeInPanel(false);
          if (viewMode === "sql" && !sqlQuery) {
            setSqlQuery(`SELECT * FROM ${tableName} LIMIT 25;`);
          }
        }}
        tableSearch={tableSearch}
        setTableSearch={setTableSearch}
        isTablesLoading={isTablesLoading}
        hasMoreTables={hasMoreTables}
        isLoadingMoreTables={isLoadingMoreTables}
        onLoadMoreTables={fetchMoreTables}
        onRefreshTables={() => fetchTables(selectedDb)}
        onCreateTable={
          canDdl
            ? () => {
                setEditingTableTarget("");
                setIsTableEditOpen(true);
              }
            : undefined
        }
        onEditTable={
          canDdl
            ? async (tableName) => {
                if (!selectedDb) return;
                const dbTableKey = `${selectedDb}:${tableName}`;
                if (!schemaCacheRef.current[dbTableKey]) {
                  try {
                    const schema = await api.getTableSchema(
                      selectedDb,
                      tableName,
                    );
                    const entry = {
                      columns: schema.columns || [],
                      foreign_keys: schema.foreign_keys || [],
                    };
                    schemaCacheRef.current[dbTableKey] = entry;
                    setAllDbTablesSchema((prev) => ({
                      ...prev,
                      [tableName]: entry,
                    }));
                  } catch (e) {
                    console.error(e);
                  }
                }
                if (tableName !== selectedTable) {
                  setSelectedTable(tableName);
                }
                setEditingTableTarget(tableName);
                setIsTableEditOpen(true);
              }
            : undefined
        }
        onDeleteTable={
          canDdl
            ? (tableName) => {
                setDeleteTableTarget(tableName);
              }
            : undefined
        }
        canDdl={canDdl}
      />

      {/* ─── PANE 2: MAIN WORKSPACE CANVAS ─── */}
      <main className="flex-1 flex flex-col min-w-0 min-h-0 overflow-hidden bg-[#0c0c0c] relative z-10">
        {/* Workspace Top Toolbar */}
        <TableToolbar
          viewMode={viewMode}
          setViewMode={(mode) => {
            setViewMode(mode);
            if (mode === "schema") {
              setSelectedTable("");
            }
          }}
          gridSubTab={gridSubTab}
          setGridSubTab={setGridSubTab}
          selectedTable={selectedTable}
          columns={columns}
          selectedCount={selectedRowIndices.size}
          onDeleteSelected={
            canDelete ? () => setIsDeleteBatchConfirmOpen(true) : undefined
          }
          onExportSelected={(format) => {
            const rowsToExport =
              selectedRowIndices.size > 0
                ? Array.from(selectedRowIndices)
                    .map((idx) => rows[idx])
                    .filter(Boolean)
                : rows;
            exportTableData(format, selectedTable, rowsToExport, columns);
          }}
          onOpenInsertRow={handleOpenInsertRow}
          onOpenAddColumn={openAddColumn}
          canInsert={canInsert}
          canDdl={canDdl}
          activeFilter={activeFilter}
          setActiveFilter={setActiveFilter}
          filterCol={filterCol}
          setFilterCol={setFilterCol}
          filterOp={filterOp}
          setFilterOp={setFilterOp}
          filterVal={filterVal}
          setFilterVal={setFilterVal}
          activeSort={activeSort}
          setActiveSort={setActiveSort}
          sortCol={sortCol}
          setSortCol={setSortCol}
          sortOrder={sortOrder}
          setSortOrder={setSortOrder}
          pageSize={pageSize}
          setPageSize={(sz) => {
            setPageSize(sz);
            setCursor(null);
            setCursorHistory([]);
            setCurrentPage(1);
          }}
          currentPage={currentPage}
          onJumpToPage={(targetPage) => {
            if (targetPage < 1) return false;
            if (targetPage === 1) {
              if (currentPage !== 1) {
                setCursor(null);
                setCursorHistory([]);
                loadTableData({
                  targetCursor: null,
                  targetPage: 1,
                  reloadSchema: false,
                });
              }
              return true;
            }
            if (targetPage === currentPage) {
              return true;
            }
            if (targetPage === currentPage + 1 && hasNextPage && cursor) {
              const nextHistory = [...cursorHistory];
              nextHistory[currentPage - 1] = cursor;
              setCursorHistory(nextHistory);
              loadTableData({
                targetCursor: cursor,
                targetPage,
                reloadSchema: false,
              });
              return true;
            }
            if (
              targetPage < currentPage &&
              cursorHistory.length >= targetPage - 1
            ) {
              const newHistory = cursorHistory.slice(0, targetPage - 1);
              const targetCursor = newHistory[newHistory.length - 1] || null;
              setCursorHistory(newHistory);
              loadTableData({
                targetCursor,
                targetPage,
                reloadSchema: false,
              });
              return true;
            }

            // Arbitrary page jump via backend OFFSET
            setCursor(null);
            setCursorHistory([]);
            loadTableData({ targetPage, reloadSchema: false });
            return true;
          }}
          onPrevPage={() => {
            if (currentPage <= 1) return;
            const prevPage = currentPage - 1;
            if (prevPage === 1) {
              setCursor(null);
              setCursorHistory([]);
              loadTableData({
                targetCursor: null,
                targetPage: 1,
                reloadSchema: false,
              });
              return;
            }
            if (cursorHistory.length >= prevPage - 1) {
              const newHistory = cursorHistory.slice(0, prevPage - 1);
              const prevCursor = newHistory[newHistory.length - 1] || null;
              setCursorHistory(newHistory);
              loadTableData({
                targetCursor: prevCursor,
                targetPage: prevPage,
                reloadSchema: false,
              });
            } else {
              loadTableData({ targetPage: prevPage, reloadSchema: false });
            }
          }}
          onNextPage={() => {
            if (hasNextPage && cursor) {
              const nextHistory = [...cursorHistory];
              nextHistory[currentPage - 1] = cursor;
              setCursorHistory(nextHistory);
              loadTableData({
                targetCursor: cursor,
                targetPage: currentPage + 1,
                reloadSchema: false,
              });
            }
          }}
          hasPrevPage={currentPage > 1}
          hasNextPage={hasNextPage}
          onReload={() => loadTableData({ reloadSchema: true })}
          isRowsLoading={isRowsLoading}
          isSchemaLoading={isSchemaLoading}
          onSelectSqlMode={() => {
            setViewMode("sql");
            if (!sqlQuery && selectedTable) {
              setSqlQuery(`SELECT * FROM ${selectedTable} LIMIT 25;`);
            }
          }}
          schemaSearchTerm={schemaSearchTerm}
          setSchemaSearchTerm={setSchemaSearchTerm}
          activeSchema="public"
          onCopySql={(_format) => handleCopy(fullSqlDdl, "schema_sql")}
          onCopyMarkdown={() =>
            handleCopy(fullMarkdownSchema, "schema_markdown")
          }
          onDownloadPng={handleDownloadPng}
          onDownloadSvg={handleDownloadSvg}
          copiedKey={copiedKey}
          onAutoLayout={() => setSchemaAutoLayoutTrigger((prev) => prev + 1)}
          zoomScale={schemaTransform.scale}
          onZoomIn={() =>
            setSchemaTransform((prev) => {
              const newScale = Math.min(
                Number((prev.scale + 0.15).toFixed(3)),
                2.2,
              );
              const ratio = newScale / prev.scale;
              const cx = (window.innerWidth - 260) / 2;
              const cy = (window.innerHeight - 140) / 2;
              return {
                scale: newScale,
                x: Math.round(cx - (cx - prev.x) * ratio),
                y: Math.round(cy - (cy - prev.y) * ratio),
              };
            })
          }
          onZoomOut={() =>
            setSchemaTransform((prev) => {
              const newScale = Math.max(
                Number((prev.scale - 0.15).toFixed(3)),
                0.3,
              );
              const ratio = newScale / prev.scale;
              const cx = (window.innerWidth - 260) / 2;
              const cy = (window.innerHeight - 140) / 2;
              return {
                scale: newScale,
                x: Math.round(cx - (cx - prev.x) * ratio),
                y: Math.round(cy - (cy - prev.y) * ratio),
              };
            })
          }
          onResetZoom={() => setSchemaResetViewTrigger((prev) => prev + 1)}
          sqlLayoutMode={sqlLayoutMode}
          onSetSqlLayoutMode={setSqlLayoutMode}
          onExecuteSql={handleExecuteSql}
          onFormatSql={handleFormatSql}
          isExecutingSql={isExecutingSql}
          canExecuteSql={Boolean(sqlQuery.trim())}
          continueOnError={continueOnError}
          onToggleContinueOnError={setContinueOnError}
        />

        {/* Mode 1: Table Grid (Spreadsheet Editor) */}
        {viewMode === "grid" && (
          <TableGridView
            selectedTable={selectedTable}
            columns={columns}
            foreignKeys={foreignKeys}
            columnWidths={columnWidths}
            getColWidth={getColWidth}
            rows={rows}
            isSchemaLoading={isSchemaLoading}
            isRowsLoading={isRowsLoading}
            rowsError={rowsError}
            onRetry={() => loadTableData({ reloadSchema: true })}
            selectedRowIndex={selectedRowIndex}
            selectedRowIndices={selectedRowIndices}
            onSelectRow={(idx, openPanel) => handleSelectRow(idx, openPanel)}
            onToggleRowSelect={(e, idx) => handleToggleRowSelect(e, idx)}
            onToggleAllRows={handleToggleAllRows}
            selectedCell={selectedCell}
            onSelectCell={(cell) => setSelectedCell(cell)}
            onStartCellEdit={(rowIndex, colName, cellEl) =>
              handleStartCellEdit(rowIndex, colName, cellEl)
            }
            isColReadOnly={(col) => !canUpdate || isColReadOnly(col)}
            onCellContextMenu={(e, rowIndex, colName, rawValue, isReadOnly) => {
              setGridContextMenu({
                x: e.clientX,
                y: e.clientY,
                rowIndex,
                colName,
                rawValue,
                isReadOnly,
              });
            }}
            activeColumnMenu={activeColumnMenu}
            onOpenColumnMenu={(menu) => setActiveColumnMenu(menu)}
            onResizeStart={(e, colName, width) =>
              handleResizeStart(e, colName, width)
            }
            onOpenAddColumn={openAddColumn}
            onOpenInsertRow={handleOpenInsertRow}
            onOpenFkPicker={(target) => setFkPickerTarget(target)}
            onOpenFkPreview={(target) => setFkPreviewTarget(target)}
            viewMode={viewMode}
            setViewMode={setViewMode}
            gridSubTab={gridSubTab}
            setGridSubTab={setGridSubTab}
            onOpenInSqlEditor={(ddl: string) => {
              setSqlQuery(ddl);
              setViewMode("sql");
            }}
          />
        )}

        {/* Mode 2: Schema & ER (Connected Table Relations) */}
        {viewMode === "schema" && (
          <SchemaView
            selectedDb={selectedDb}
            selectedTable={selectedTable}
            tables={tables}
            columns={columns}
            foreignKeys={foreignKeys}
            allDbTablesSchema={allDbTablesSchema}
            copiedKey={copiedKey}
            handleCopy={handleCopy}
            onSelectTable={(tableName) => {
              if (selectedTable === tableName) {
                setSelectedTable("");
              } else {
                setSelectedTable(tableName);
              }
              setSelectedRowIndex(null);
            }}
            searchTerm={schemaSearchTerm}
            transform={schemaTransform}
            setTransform={setSchemaTransform}
            autoLayoutTrigger={schemaAutoLayoutTrigger}
            resetViewTrigger={schemaResetViewTrigger}
            onEditTable={async (tableName) => {
              if (!selectedDb) return;
              const dbTableKey = `${selectedDb}:${tableName}`;
              if (!schemaCacheRef.current[dbTableKey]) {
                try {
                  const schema = await api.getTableSchema(
                    selectedDb,
                    tableName,
                  );
                  const entry = {
                    columns: schema.columns || [],
                    foreign_keys: schema.foreign_keys || [],
                  };
                  schemaCacheRef.current[dbTableKey] = entry;
                  setAllDbTablesSchema((prev) => ({
                    ...prev,
                    [tableName]: entry,
                  }));
                } catch (e) {
                  console.error(e);
                }
              }
              setEditingTableTarget(tableName);
              setSelectedTable(tableName);
              setIsTableEditOpen(true);
            }}
            onEditColumn={(tableName, col) => {
              setSelectedTable(tableName);
              const tableFks =
                allDbTablesSchema[tableName]?.foreign_keys || foreignKeys;
              const fk = tableFks.find((f) => f.column === col.name);
              openEditColumn(col, fk);
            }}
            onViewInTableEditor={(tableName) => {
              setSelectedTable(tableName);
              setViewMode("grid");
              setGridSubTab("data");
            }}
          />
        )}

        {/* Mode 3: SQL Console */}
        {viewMode === "sql" && (
          <SqlConsoleView
            selectedDb={selectedDb}
            selectedTable={selectedTable}
            sqlQuery={sqlQuery}
            setSqlQuery={setSqlQuery}
            isExecutingSql={isExecutingSql}
            sqlResult={sqlResult}
            sqlError={sqlError}
            sqlDuration={sqlDuration}
            chunkProgress={chunkProgress}
            batchSummary={batchSummary}
            handleExecuteSql={handleExecuteSql}
            handleCancelSql={handleCancelSql}
            tables={tables}
            allDbTablesSchema={allDbTablesSchema}
            layoutMode={sqlLayoutMode}
            setLayoutMode={setSqlLayoutMode}
          />
        )}
      </main>

      {/* ─── PANE 3: RIGHT OVERFLOW DRAWER PANEL (Row Inspector) ─── */}
      <RowInspectorSlideOver
        isOpen={isDetailsOpen && viewMode === "grid"}
        onClose={() => {
          if (hasRowChanges) {
            setIsDiscardRowConfirmOpen(true);
          } else {
            setIsDetailsOpen(false);
            setIsInsertModeInPanel(false);
            setInspectorTab("details");
          }
        }}
        isInsertMode={isInsertModeInPanel}
        activeRow={activeRow}
        selectedRowIndex={selectedRowIndex}
        selectedTable={selectedTable}
        columns={columns}
        foreignKeys={foreignKeys}
        rowEditValues={rowEditValues}
        setRowEditValues={setRowEditValues}
        inspectorTab={inspectorTab}
        setInspectorTab={setInspectorTab}
        isSavingRow={isSavingRow}
        hasRowChanges={hasRowChanges}
        handleSaveRowEdit={handleSaveRowEdit}
        handleInsertRowFromPanel={handleInsertRowFromPanel}
        onRequestDeleteRow={(row) => setDeleteRowTarget(row)}
        onOpenFkPicker={(target) => setFkPickerTarget(target)}
        isColReadOnly={(col) => !canUpdate || isColReadOnly(col)}
        canInsert={canInsert}
        canUpdate={canUpdate}
        canDelete={canDelete}
      />

      {/* ─── Discard Row Changes Confirm Dialog ─── */}
      <ConfirmDialog
        isOpen={isDiscardRowConfirmOpen}
        title={isInsertModeInPanel ? "Discard New Row?" : "Discard Changes?"}
        description={
          isInsertModeInPanel
            ? "You have unsaved values for this new record. If you leave now, the row will not be created."
            : "You have unsaved edits in this row. Are you sure you want to discard your changes?"
        }
        confirmLabel="Discard"
        cancelLabel="Keep Editing"
        variant="warning"
        onConfirm={() => {
          setIsDiscardRowConfirmOpen(false);
          setIsDetailsOpen(false);
          setIsInsertModeInPanel(false);
          setInspectorTab("details");
          if (activeRow) {
            setRowEditValues({ ...activeRow });
          } else {
            setRowEditValues({});
          }
        }}
        onClose={() => setIsDiscardRowConfirmOpen(false)}
      />

      {/* ─── Delete Row Confirm Dialog ─── */}
      <ConfirmDialog
        isOpen={!!deleteRowTarget}
        title="Delete Row"
        description="Are you sure you want to permanently delete this row? This action cannot be reversed."
        confirmLabel="Delete"
        variant="danger"
        onConfirm={handleDeleteRow}
        onClose={() => setDeleteRowTarget(null)}
      />

      {/* ─── Delete Selected Rows (Batch Delete) Confirm Dialog ─── */}
      <ConfirmDialog
        isOpen={isDeleteBatchConfirmOpen}
        title={`Delete ${selectedRowIndices.size} Selected Row${selectedRowIndices.size > 1 ? "s" : ""}`}
        description={`Are you sure you want to permanently delete ${selectedRowIndices.size} selected row${selectedRowIndices.size > 1 ? "s" : ""}? This action cannot be reversed.`}
        confirmLabel={isBatchDeleting ? "Deleting..." : "Delete Selected"}
        variant="danger"
        onConfirm={handleDeleteSelectedRows}
        onClose={() => setIsDeleteBatchConfirmOpen(false)}
      />

      {/* ─── Inline Cell Popover Editor ─── */}
      {editingCell &&
        (() => {
          const normType = editingCell.column?.type?.toLowerCase() || "";
          const isBool =
            normType.includes("bool") ||
            normType === "bit" ||
            typeof editingCell.initialValue === "boolean";
          const isDate = normType === "date";
          const isTimeOrTimestamp =
            normType.includes("time") || normType.includes("timestamp");
          const isDateTime = isDate || isTimeOrTimestamp;
          const isJson =
            normType.includes("json") ||
            (typeof editingCell.initialValue === "object" &&
              editingCell.initialValue !== null);
          const isNumeric =
            normType.includes("int") ||
            normType.includes("float") ||
            normType.includes("double") ||
            normType.includes("decimal") ||
            normType.includes("numeric") ||
            normType.includes("real") ||
            normType.includes("serial") ||
            typeof editingCell.initialValue === "number";

          if (isBool) {
            return (
              <InlineBooleanPopover
                editingCell={editingCell}
                onSave={handleCommitCellEdit}
                onCancel={() => setEditingCell(null)}
              />
            );
          }

          if (isNumeric) {
            return (
              <InlineNumberPopover
                editingCell={editingCell}
                onChange={(val) =>
                  setEditingCell((prev) =>
                    prev ? { ...prev, currentValue: val } : null,
                  )
                }
                onSave={handleCommitCellEdit}
                onCancel={() => setEditingCell(null)}
                onExpand={() => {
                  const current = editingCell;
                  setEditingCell(null);
                  const fk = foreignKeys.find(
                    (f) => f.column === current.colName,
                  );
                  if (fk) {
                    setFkPickerTarget({
                      rowIndex: current.rowIndex,
                      column: current.colName,
                      fk,
                      currentValue: current.currentValue,
                    });
                  } else {
                    setExpandedInlineCell({
                      rowIndex: current.rowIndex,
                      colName: current.colName,
                      value: current.currentValue,
                      initialValue: current.currentValue,
                    });
                  }
                }}
              />
            );
          }

          if (isJson) {
            return (
              <InlineJsonPopover
                editingCell={editingCell}
                onChange={(val) =>
                  setEditingCell((prev) =>
                    prev ? { ...prev, currentValue: val } : null,
                  )
                }
                onSave={handleCommitCellEdit}
                onCancel={() => setEditingCell(null)}
                onExpand={() => {
                  const current = editingCell;
                  setEditingCell(null);
                  const fk = foreignKeys.find(
                    (f) => f.column === current.colName,
                  );
                  if (fk) {
                    setFkPickerTarget({
                      rowIndex: current.rowIndex,
                      column: current.colName,
                      fk,
                      currentValue: current.currentValue,
                    });
                  } else {
                    setExpandedInlineCell({
                      rowIndex: current.rowIndex,
                      colName: current.colName,
                      value: current.currentValue,
                      initialValue: current.currentValue,
                    });
                  }
                }}
              />
            );
          }

          if (isDateTime) {
            return (
              <InlineDateTimePickerPopover
                editingCell={editingCell}
                onChange={(val) =>
                  setEditingCell((prev) =>
                    prev ? { ...prev, currentValue: val } : null,
                  )
                }
                onSave={handleCommitCellEdit}
                onCancel={() => setEditingCell(null)}
                onExpand={() => {
                  const current = editingCell;
                  setEditingCell(null);
                  const fk = foreignKeys.find(
                    (f) => f.column === current.colName,
                  );
                  if (fk) {
                    setFkPickerTarget({
                      rowIndex: current.rowIndex,
                      column: current.colName,
                      fk,
                      currentValue: current.currentValue,
                    });
                  } else {
                    setExpandedInlineCell({
                      rowIndex: current.rowIndex,
                      colName: current.colName,
                      value: current.currentValue,
                      initialValue: current.currentValue,
                    });
                  }
                }}
              />
            );
          }

          return (
            <InlineTextPopover
              editingCell={editingCell}
              onChange={(val) =>
                setEditingCell((prev) =>
                  prev ? { ...prev, currentValue: val } : null,
                )
              }
              onSave={handleCommitCellEdit}
              onCancel={() => setEditingCell(null)}
              onExpand={() => {
                const current = editingCell;
                setEditingCell(null);
                setExpandedInlineCell({
                  rowIndex: current.rowIndex,
                  colName: current.colName,
                  value: current.currentValue,
                  initialValue: current.currentValue,
                });
              }}
            />
          );
        })()}

      {/* ─── Expanded Inline Cell SlideOver Panel ─── */}
      <SlideOver
        isOpen={!!expandedInlineCell}
        onClose={() => {
          if (hasExpandedCellChanges) {
            setIsDiscardExpandedCellConfirmOpen(true);
          } else {
            setExpandedInlineCell(null);
          }
        }}
        width="w-[520px] max-w-full"
        title={expandedInlineCell?.colName || "Field"}
        subtitle="Edit field value"
      >
        <div className="flex-1 flex flex-col min-h-0 bg-[#0e0e0e] overflow-hidden font-sans">
          <div className="flex-1 p-4 sm:p-5 flex flex-col min-h-0 space-y-2 overflow-hidden">
            <div className="flex items-center justify-between">
              <label className="text-[13.5px] font-medium text-white font-sans">
                Value
              </label>
              <span className="text-[12px] font-sans text-[#777777]">
                {(expandedInlineCell?.value || "").length} chars ·{" "}
                {(expandedInlineCell?.value || "").split("\n").length} lines
              </span>
            </div>
            <textarea
              value={expandedInlineCell?.value || ""}
              onChange={(e) =>
                setExpandedInlineCell((prev) =>
                  prev ? { ...prev, value: e.target.value } : null,
                )
              }
              autoFocus
              spellCheck={false}
              className="flex-1 w-full rounded-[6px] border border-[#262626] bg-[#121212] p-3 text-[14px] leading-relaxed text-white font-sans focus:outline-none focus:border-[#383838] focus:ring-1 focus:ring-[#383838] resize-none placeholder-[#555555] transition-colors whitespace-pre"
              placeholder="Enter value..."
            />
          </div>

          <div className="px-5 py-3 border-t border-[#222222] bg-[#0c0c0c] flex items-center justify-end gap-2.5 font-sans shrink-0">
            <button
              type="button"
              onClick={() => {
                if (hasExpandedCellChanges) {
                  setIsDiscardExpandedCellConfirmOpen(true);
                } else {
                  setExpandedInlineCell(null);
                }
              }}
              className="inline-flex items-center justify-center h-9 px-4 rounded-[6px] text-[13.5px] font-medium text-[#cccccc] hover:text-white bg-transparent hover:bg-[#161616] border border-[#262626] hover:border-[#383838] transition-colors cursor-pointer font-sans"
            >
              Cancel
            </button>
            <button
              type="button"
              onClick={async () => {
                if (!expandedInlineCell) return;
                const { rowIndex, colName, value } = expandedInlineCell;
                setExpandedInlineCell(null);
                await handleSaveCellEdit(rowIndex, colName, value);
              }}
              className="flex items-center justify-center h-9 px-4 rounded-[6px] font-medium text-white bg-[#1a1a1a] hover:bg-[#252525] border border-[#2e2e2e] hover:border-[#404040] transition-colors cursor-pointer text-[13.5px] font-sans shadow-xs"
            >
              Apply
            </button>
          </div>
        </div>
      </SlideOver>

      {/* ─── Discard Expanded Cell Confirm Dialog ─── */}
      <ConfirmDialog
        isOpen={isDiscardExpandedCellConfirmOpen}
        title="Discard Cell Edits?"
        description={`You have unsaved changes in "${expandedInlineCell?.colName || "field"}". Are you sure you want to discard your edits?`}
        confirmLabel="Discard"
        cancelLabel="Keep Editing"
        variant="warning"
        onConfirm={() => {
          setIsDiscardExpandedCellConfirmOpen(false);
          setExpandedInlineCell(null);
        }}
        onClose={() => setIsDiscardExpandedCellConfirmOpen(false)}
      />

      {/* ─── Add / Update Column SlideOver ─── */}
      <ColumnSlideOver
        isOpen={isAddColumnOpen}
        onClose={() => {
          if (hasColumnChanges) {
            setIsDiscardColumnConfirmOpen(true);
          } else {
            setIsAddColumnOpen(false);
            setEditingColumn(null);
            resetColumnForm();
          }
        }}
        editingColumn={editingColumn}
        selectedTable={selectedTable}
        tables={tables}
        schemaCache={{ ...allDbTablesSchema, ...schemaCacheRef.current }}
        createColumnError={createColumnError}
        newColName={newColName}
        setNewColName={setNewColName}
        newColType={newColType}
        setNewColType={setNewColType}
        newColIsArray={newColIsArray}
        setNewColIsArray={setNewColIsArray}
        newColDescription={newColDescription}
        setNewColDescription={setNewColDescription}
        newColDefault={newColDefault}
        setNewColDefault={setNewColDefault}
        newColNullable={newColNullable}
        setNewColNullable={setNewColNullable}
        newColIsUnique={newColIsUnique}
        setNewColIsUnique={setNewColIsUnique}
        newColIsPk={newColIsPk}
        setNewColIsPk={setNewColIsPk}
        newColCheck={newColCheck}
        setNewColCheck={setNewColCheck}
        newColFkSchema={newColFkSchema}
        setNewColFkSchema={setNewColFkSchema}
        newColFkTable={newColFkTable}
        setNewColFkTable={setNewColFkTable}
        newColFkColumn={newColFkColumn}
        setNewColFkColumn={setNewColFkColumn}
        newColFkOnUpdate={newColFkOnUpdate}
        setNewColFkOnUpdate={setNewColFkOnUpdate}
        newColFkOnDelete={newColFkOnDelete}
        setNewColFkOnDelete={setNewColFkOnDelete}
        isFkModalOpen={isFkModalOpen}
        setIsFkModalOpen={setIsFkModalOpen}
        draftFkSchema={draftFkSchema}
        setDraftFkSchema={setDraftFkSchema}
        draftFkTable={draftFkTable}
        setDraftFkTable={setDraftFkTable}
        draftFkColumn={draftFkColumn}
        setDraftFkColumn={setDraftFkColumn}
        draftFkPairs={draftFkPairs}
        setDraftFkPairs={setDraftFkPairs}
        draftFkOnUpdate={draftFkOnUpdate}
        setDraftFkOnUpdate={setDraftFkOnUpdate}
        draftFkOnDelete={draftFkOnDelete}
        setDraftFkOnDelete={setDraftFkOnDelete}
        isDiscardFkConfirmOpen={isDiscardFkConfirmOpen}
        setIsDiscardFkConfirmOpen={setIsDiscardFkConfirmOpen}
        handleRequestCloseFkModal={handleRequestCloseFkModal}
        handleSelectFkTargetTable={handleSelectFkTargetTable}
        isCreatingColumn={isCreatingColumn}
        hasColumnChanges={hasColumnChanges}
        handleSaveColumn={handleSaveColumn}
        onRequestDeleteColumn={(col) => setDeleteColumnTarget(col)}
      />

      {/* ─── Discard Column Changes Confirm Dialog ─── */}
      <ConfirmDialog
        isOpen={isDiscardColumnConfirmOpen}
        title={
          editingColumn ? "Discard Column Changes?" : "Discard New Column?"
        }
        description={
          editingColumn
            ? `You have unsaved changes for column "${editingColumn.name}". If you discard, these changes will not be applied.`
            : "You have entered values for a new column. If you discard, the column will not be created."
        }
        confirmLabel="Discard"
        cancelLabel="Keep Editing"
        variant="warning"
        onConfirm={() => {
          setIsDiscardColumnConfirmOpen(false);
          setIsAddColumnOpen(false);
          setEditingColumn(null);
          resetColumnForm();
        }}
        onClose={() => setIsDiscardColumnConfirmOpen(false)}
      />

      {/* ─── Foreign Key Reference Record Picker Modal ─── */}
      {fkPickerTarget && selectedDb && (
        <ForeignKeyPickerModal
          db={selectedDb}
          fk={fkPickerTarget.fk}
          currentValue={fkPickerTarget.currentValue}
          onSelect={handleSelectFkRecord}
          onClose={() => setFkPickerTarget(null)}
        />
      )}

      {/* ─── Foreign Key Record Preview Popover ─── */}
      {fkPreviewTarget && selectedDb && (
        <ForeignKeyRecordPreviewPopover
          db={selectedDb}
          fk={fkPreviewTarget.fk}
          currentValue={fkPreviewTarget.currentValue}
          anchorRect={fkPreviewTarget.rect}
          onClose={() => setFkPreviewTarget(null)}
          onOpenTable={handleOpenReferencedTable}
        />
      )}

      {/* ─── Column Header Action Dropdown Menu ─── */}
      {activeColumnMenu && (
        <ColumnContextMenu
          activeColumnMenu={activeColumnMenu}
          activeSort={activeSort}
          foreignKeys={foreignKeys}
          copiedKey={copiedKey}
          selectedDb={selectedDb}
          selectedTable={selectedTable}
          onClose={() => setActiveColumnMenu(null)}
          onSetSort={(sort) => setActiveSort(sort)}
          onCopyName={(name) => {
            navigator.clipboard.writeText(name);
            setCopiedKey(name);
            setTimeout(() => setCopiedKey(null), 2000);
          }}
          onOpenEditColumn={(col) => {
            const fk = foreignKeys.find((f) => f.column === col.name);
            openEditColumn(col, fk);
          }}
          onResetWidth={(colName) => {
            setColumnWidths((prev) => {
              const next = { ...prev };
              delete next[colName];
              if (selectedDb && selectedTable) {
                try {
                  localStorage.setItem(
                    "axiom:col_widths:" + selectedDb + ":" + selectedTable,
                    JSON.stringify(next),
                  );
                } catch {}
              }
              return next;
            });
          }}
          onRequestDeleteColumn={(col) => setDeleteColumnTarget(col)}
        />
      )}

      {/* ─── Row & Cell Context Menu ─── */}
      {gridContextMenu && (
        <GridContextMenu
          menu={gridContextMenu}
          rowRecord={rows[gridContextMenu.rowIndex]}
          onClose={() => setGridContextMenu(null)}
          onEditCell={(rowIndex, colName) => {
            const cellEl = document.querySelector(
              `[data-cell-row="${rowIndex}"][data-cell-col="${colName}"]`,
            ) as HTMLElement;
            if (cellEl) {
              handleStartCellEdit(rowIndex, colName, cellEl);
            }
          }}
          onOpenRowDetails={(rowIndex) => {
            handleSelectRow(rowIndex, true);
          }}
          onSetCellNull={(rowIndex, colName) => {
            handleSaveCellEdit(rowIndex, colName, null);
          }}
          onDeleteRow={(rowIndex) => {
            const targetRow = rows[rowIndex];
            if (targetRow) {
              setDeleteRowTarget(targetRow);
            }
          }}
        />
      )}

      {/* ─── Delete Column Confirm Dialog ─── */}
      <ConfirmDialog
        isOpen={!!deleteColumnTarget}
        title={`Delete column "${deleteColumnTarget?.name}"?`}
        description={`Are you sure you want to delete the column "${deleteColumnTarget?.name}" from table "${selectedTable}"? All data in this column will be permanently deleted. This action cannot be undone.`}
        confirmLabel={isDeletingColumn ? "Deleting..." : "Delete column"}
        cancelLabel="Cancel"
        variant="danger"
        onConfirm={handleDeleteColumn}
        onClose={() => setDeleteColumnTarget(null)}
      />

      {/* ─── Delete Table Confirm Dialog ─── */}
      <DeleteTableDialog
        isOpen={!!deleteTableTarget}
        targetTable={deleteTableTarget}
        database={selectedDb}
        isDeleting={isDeletingTable}
        onConfirm={handleDeleteTable}
        onClose={() => setDeleteTableTarget(null)}
      />

      {/* ─── Supabase Studio-style Create / Update Table SlideOver ─── */}
      {isTableEditOpen && (
        <TableEditSlideOver
          isOpen={isTableEditOpen}
          onClose={() => {
            setIsTableEditOpen(false);
            setEditingTableTarget("");
          }}
          selectedDb={selectedDb}
          tableName={editingTableTarget}
          tables={tables}
          columns={
            editingTableTarget
              ? allDbTablesSchema[editingTableTarget]?.columns ||
                schemaCacheRef.current[
                  `${selectedDb}:${editingTableTarget}`
                ]?.columns ||
                []
              : []
          }
          foreignKeys={
            editingTableTarget
              ? allDbTablesSchema[editingTableTarget]?.foreign_keys ||
                schemaCacheRef.current[
                  `${selectedDb}:${editingTableTarget}`
                ]?.foreign_keys ||
                []
              : []
          }
          onRequestDeleteTable={(tbl) => setDeleteTableTarget(tbl)}
          onSave={async ({
            newName,
            columns: updatedCols,
            foreignKeys: updatedFks,
          }) => {
            const oldName = editingTableTarget;
            const currentDb = databases.find((d) => d.alias === selectedDb);
            const engineType = currentDb?.engine?.toLowerCase() || "";

            // Handle CREATE TABLE mode
            if (!oldName) {
              const colDefs = updatedCols.map((c) => {
                const normType = c.type.toLowerCase();
                const isIntPk =
                  c.primaryKey &&
                  (normType.includes("int") || normType.includes("serial"));
                const hasExplicitDefault =
                  c.defaultValue &&
                  c.defaultValue.trim() !== "" &&
                  c.defaultValue.toUpperCase() !== "NULL";

                let def = "";
                if (
                  engineType.includes("mysql") ||
                  engineType.includes("mariadb")
                ) {
                  if (isIntPk && !hasExplicitDefault) {
                    def = `\`${c.name.replace(/`/g, "``")}\` ${c.type} AUTO_INCREMENT PRIMARY KEY`;
                  } else {
                    def = `\`${c.name.replace(/`/g, "``")}\` ${c.type}`;
                    if (c.primaryKey) def += " PRIMARY KEY";
                    if (!c.nullable) def += " NOT NULL";
                    if (c.unique && !c.primaryKey) def += " UNIQUE";
                    if (hasExplicitDefault) def += ` DEFAULT ${c.defaultValue}`;
                  }
                } else if (
                  engineType.includes("mssql") ||
                  engineType.includes("sqlserver")
                ) {
                  if (isIntPk && !hasExplicitDefault) {
                    def = `[${c.name.replace(/]/g, "]]")}] ${c.type} IDENTITY(1,1) PRIMARY KEY`;
                  } else {
                    def = `[${c.name.replace(/]/g, "]]")}] ${c.type}`;
                    if (c.primaryKey) def += " PRIMARY KEY";
                    if (!c.nullable) def += " NOT NULL";
                    if (c.unique && !c.primaryKey) def += " UNIQUE";
                    if (hasExplicitDefault) def += ` DEFAULT ${c.defaultValue}`;
                  }
                } else if (
                  engineType.includes("sqlite") ||
                  engineType.includes("libsql")
                ) {
                  if (isIntPk && !hasExplicitDefault) {
                    def = `"${c.name.replace(/"/g, '""')}" INTEGER PRIMARY KEY AUTOINCREMENT`;
                  } else {
                    def = `"${c.name.replace(/"/g, '""')}" ${c.type}`;
                    if (c.primaryKey) def += " PRIMARY KEY";
                    if (!c.nullable) def += " NOT NULL";
                    if (c.unique && !c.primaryKey) def += " UNIQUE";
                    if (hasExplicitDefault) def += ` DEFAULT ${c.defaultValue}`;
                  }
                } else {
                  // PostgreSQL & Default
                  if (isIntPk && !hasExplicitDefault) {
                    const pgType = normType.includes("8")
                      ? "bigint"
                      : normType.includes("2")
                        ? "smallint"
                        : "integer";
                    def = `"${c.name.replace(/"/g, '""')}" ${pgType} GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY`;
                  } else {
                    def = `"${c.name.replace(/"/g, '""')}" ${c.type}`;
                    if (c.primaryKey) def += " PRIMARY KEY";
                    if (!c.nullable) def += " NOT NULL";
                    if (c.unique && !c.primaryKey) def += " UNIQUE";
                    if (hasExplicitDefault) def += ` DEFAULT ${c.defaultValue}`;
                  }
                }
                return def;
              });

              const fkDefs = updatedFks.map((fk) => {
                if (
                  engineType.includes("mysql") ||
                  engineType.includes("mariadb")
                ) {
                  return `CONSTRAINT \`fk_${newName}_${fk.column}\` FOREIGN KEY (\`${fk.column}\`) REFERENCES \`${fk.referenced_table}\` (\`${fk.referenced_column}\`)`;
                } else if (
                  engineType.includes("mssql") ||
                  engineType.includes("sqlserver")
                ) {
                  return `CONSTRAINT [fk_${newName}_${fk.column}] FOREIGN KEY ([${fk.column}]) REFERENCES [${fk.referenced_table}] ([${fk.referenced_column}])`;
                } else {
                  return `CONSTRAINT "fk_${newName}_${fk.column}" FOREIGN KEY ("${fk.column}") REFERENCES "${fk.referenced_table}" ("${fk.referenced_column}")`;
                }
              });

              const allDefs = [...colDefs, ...fkDefs].join(",\n  ");
              let createSql = "";
              if (
                engineType.includes("mysql") ||
                engineType.includes("mariadb")
              ) {
                createSql = `CREATE TABLE \`${newName.replace(/`/g, "``")}\` (\n  ${allDefs}\n);`;
              } else if (
                engineType.includes("mssql") ||
                engineType.includes("sqlserver")
              ) {
                createSql = `CREATE TABLE [${newName.replace(/]/g, "]]")}] (\n  ${allDefs}\n);`;
              } else {
                createSql = `CREATE TABLE "${newName.replace(/"/g, '""')}" (\n  ${allDefs}\n);`;
              }

              await api.executeSqlQuery(selectedDb, createSql);
              delete schemaCacheRef.current[`${selectedDb}:${newName}`];
              await fetchTables(selectedDb);
              setSelectedTable(newName);
              setIsTableEditOpen(false);
              setEditingTableTarget("");
              return;
            }

            // Handle ALTER TABLE mode
            const currentTableData = allDbTablesSchema[oldName] || {
              columns: [],
              foreign_keys: [],
            };
            const existingCols = currentTableData.columns || [];
            const existingFks = currentTableData.foreign_keys || [];

            // Build DDL statements
            const statements: string[] = [];

            // 1. Table rename if name changed
            if (newName !== oldName) {
              if (
                engineType.includes("mysql") ||
                engineType.includes("mariadb")
              ) {
                statements.push(
                  `ALTER TABLE \`${oldName.replace(/`/g, "``")}\` RENAME TO \`${newName.replace(/`/g, "``")}\`;`,
                );
              } else if (
                engineType.includes("mssql") ||
                engineType.includes("sqlserver")
              ) {
                statements.push(
                  `EXEC sp_rename '${oldName.replace(/'/g, "''")}', '${newName.replace(/'/g, "''")}';`,
                );
              } else {
                statements.push(
                  `ALTER TABLE "${oldName.replace(/"/g, '""')}" RENAME TO "${newName.replace(/"/g, '""')}";`,
                );
              }
            }

            const activeTableName = newName !== oldName ? newName : oldName;

            // 2. Identify dropped columns
            const updatedColOriginalNames = new Set(
              updatedCols.map((c) => c.originalName).filter(Boolean),
            );
            for (const ec of existingCols) {
              if (!updatedColOriginalNames.has(ec.name)) {
                if (
                  engineType.includes("mysql") ||
                  engineType.includes("mariadb")
                ) {
                  statements.push(
                    `ALTER TABLE \`${activeTableName.replace(/`/g, "``")}\` DROP COLUMN \`${ec.name.replace(/`/g, "``")}\`;`,
                  );
                } else if (
                  engineType.includes("mssql") ||
                  engineType.includes("sqlserver")
                ) {
                  statements.push(
                    `ALTER TABLE [${activeTableName.replace(/]/g, "]]")}] DROP COLUMN [${ec.name.replace(/]/g, "]]")}];`,
                  );
                } else {
                  statements.push(
                    `ALTER TABLE "${activeTableName.replace(/"/g, '""')}" DROP COLUMN "${ec.name.replace(/"/g, '""')}";`,
                  );
                }
              }
            }

            // 3. Identify added columns
            for (const uc of updatedCols) {
              if (!uc.originalName) {
                let colDef = "";
                if (
                  engineType.includes("mysql") ||
                  engineType.includes("mariadb")
                ) {
                  colDef = `\`${uc.name.replace(/`/g, "``")}\` ${uc.type}`;
                } else if (
                  engineType.includes("mssql") ||
                  engineType.includes("sqlserver")
                ) {
                  colDef = `[${uc.name.replace(/]/g, "]]")}] ${uc.type}`;
                } else {
                  colDef = `"${uc.name.replace(/"/g, '""')}" ${uc.type}`;
                }
                if (uc.primaryKey) colDef += " PRIMARY KEY";
                if (!uc.nullable) colDef += " NOT NULL";
                if (
                  uc.defaultValue &&
                  uc.defaultValue.toUpperCase() !== "NULL"
                ) {
                  colDef += ` DEFAULT ${uc.defaultValue}`;
                }

                if (
                  engineType.includes("mysql") ||
                  engineType.includes("mariadb")
                ) {
                  statements.push(
                    `ALTER TABLE \`${activeTableName.replace(/`/g, "``")}\` ADD COLUMN ${colDef};`,
                  );
                } else if (
                  engineType.includes("mssql") ||
                  engineType.includes("sqlserver")
                ) {
                  statements.push(
                    `ALTER TABLE [${activeTableName.replace(/]/g, "]]")}] ADD ${colDef};`,
                  );
                } else {
                  statements.push(
                    `ALTER TABLE "${activeTableName.replace(/"/g, '""')}" ADD COLUMN ${colDef};`,
                  );
                }
              }
            }

            // 4. Identify dropped, modified, or added foreign keys
            const existingFkMap = new Map(
              existingFks.map((f) => [f.column, f]),
            );
            const updatedFkMap = new Map(updatedFks.map((f) => [f.column, f]));

            // Dropped or modified FKs: drop old constraint
            for (const ef of existingFks) {
              const uf = updatedFkMap.get(ef.column);
              if (
                !uf ||
                uf.referenced_table !== ef.referenced_table ||
                uf.referenced_column !== ef.referenced_column
              ) {
                if (
                  engineType.includes("mysql") ||
                  engineType.includes("mariadb")
                ) {
                  statements.push(
                    `ALTER TABLE \`${activeTableName.replace(/`/g, "``")}\` DROP FOREIGN KEY \`${oldName}_${ef.column}_fkey\`;`,
                  );
                } else if (
                  engineType.includes("mssql") ||
                  engineType.includes("sqlserver")
                ) {
                  statements.push(
                    `ALTER TABLE [${activeTableName.replace(/]/g, "]]")}] DROP CONSTRAINT [${oldName}_${ef.column}_fkey];`,
                  );
                } else {
                  statements.push(
                    `ALTER TABLE "${activeTableName.replace(/"/g, '""')}" DROP CONSTRAINT IF EXISTS "${oldName}_${ef.column}_fkey";`,
                  );
                }
              }
            }

            // Added or modified FKs: add constraint
            for (const uf of updatedFks) {
              const ef = existingFkMap.get(uf.column);
              if (
                !ef ||
                ef.referenced_table !== uf.referenced_table ||
                ef.referenced_column !== uf.referenced_column
              ) {
                const constraintName = `${activeTableName}_${uf.column}_fkey`;
                if (
                  engineType.includes("mysql") ||
                  engineType.includes("mariadb")
                ) {
                  statements.push(
                    `ALTER TABLE \`${activeTableName.replace(/`/g, "``")}\` ADD CONSTRAINT \`${constraintName}\` FOREIGN KEY (\`${uf.column}\`) REFERENCES \`${uf.referenced_table}\` (\`${uf.referenced_column}\`);`,
                  );
                } else if (
                  engineType.includes("mssql") ||
                  engineType.includes("sqlserver")
                ) {
                  statements.push(
                    `ALTER TABLE [${activeTableName.replace(/]/g, "]]")}] ADD CONSTRAINT [${constraintName}] FOREIGN KEY ([${uf.column}]) REFERENCES [${uf.referenced_table}] ([${uf.referenced_column}]);`,
                  );
                } else {
                  statements.push(
                    `ALTER TABLE "${activeTableName.replace(/"/g, '""')}" ADD CONSTRAINT "${constraintName}" FOREIGN KEY ("${uf.column}") REFERENCES "${uf.referenced_table}" ("${uf.referenced_column}");`,
                  );
                }
              }
            }

            // 5. Execute DDL statements one by one. The query endpoint accepts
            // only one statement per request, so a joined script fails.
            for (let i = 0; i < statements.length; i++) {
              try {
                await api.executeSqlQuery(selectedDb, statements[i]);
              } catch (err) {
                const reason =
                  err instanceof Error ? err.message : String(err);
                throw new Error(
                  i > 0
                    ? `Failed after ${i} of ${statements.length} changes: ${reason}\n\nFailed statement:\n${statements[i]}`
                    : `Failed to update table: ${reason}\n\nFailed statement:\n${statements[i]}`,
                );
              }
            }

            // 6. Clear stale schema and refresh the table
            delete schemaCacheRef.current[`${selectedDb}:${oldName}`];
            delete schemaCacheRef.current[`${selectedDb}:${newName}`];
            setAllDbTablesSchema((prev) => {
              const next = { ...prev };
              delete next[oldName];
              delete next[newName];
              return next;
            });
            await fetchTables(selectedDb);
            setSelectedTable(newName);
            if (newName === oldName) {
              await loadTableData({ reloadSchema: true });
            }
            setIsTableEditOpen(false);
            setEditingTableTarget("");
          }}
        />
      )}
    </div>
  );
}
