/*
 * Custom hook for Row Inspector selection, drawer panel state, and Row CRUD mutations.
 * Owned by: ui/pages/table
 * Key deps: react, ../../api/client, ../../types
 */

import { useEffect, useState } from "react";
import { api } from "../../api/client";
import { ColumnInfoApi } from "../../types";
import { showAlertDialog } from "../../components/ui/AlertDialog";

export interface UseRowOperationsProps {
  selectedDb: string;
  selectedTable: string;
  columns: ColumnInfoApi[];
  rows: Record<string, unknown>[];
  setRows?: React.Dispatch<React.SetStateAction<Record<string, unknown>[]>>;
  cursorHistory?: (string | null)[];
  loadTableData: (options?: {
    targetCursor?: string | null;
    reloadSchema?: boolean;
  }) => Promise<void>;
}

export function useRowOperations({
  selectedDb,
  selectedTable,
  columns,
  rows,
  setRows,
  cursorHistory,
  loadTableData,
}: UseRowOperationsProps) {
  const [isDetailsOpen, setIsDetailsOpen] = useState(false);
  const [inspectorTab, setInspectorTab] = useState<"details" | "danger">(
    "details",
  );
  const [selectedRowIndex, setSelectedRowIndex] = useState<number | null>(null);
  const [selectedRowIndices, setSelectedRowIndices] = useState<Set<number>>(
    new Set(),
  );
  const [rowEditValues, setRowEditValues] = useState<Record<string, unknown>>(
    {},
  );
  const [isSavingRow, setIsSavingRow] = useState(false);
  const [isInsertModeInPanel, setIsInsertModeInPanel] = useState(false);

  // Row selection uses row indexes. Clear it when the visible row set changes
  // (page, sort, filter, table switch) so old indexes do not select new rows.
  const rowIdentityKey = (() => {
    const pkCol = columns.find((c) => c.primary_key);
    if (pkCol) {
      return rows.map((r) => String(r[pkCol.name])).join("\u0000");
    }
    return rows.map((r) => JSON.stringify(r)).join("\u0000");
  })();

  useEffect(() => {
    setSelectedRowIndices(new Set());
    setSelectedRowIndex(null);
  }, [rowIdentityKey, selectedDb, selectedTable]);

  // Delete Row State
  const [deleteRowTarget, setDeleteRowTarget] = useState<Record<
    string,
    unknown
  > | null>(null);
  const [isDeleting, setIsDeleting] = useState(false);

  const handleSelectRow = (index: number, openDrawer = false) => {
    setSelectedRowIndex(index);
    setIsInsertModeInPanel(false);
    if (openDrawer) {
      setIsDetailsOpen(true);
    }
    if (rows[index]) {
      setRowEditValues({ ...rows[index] });
    }
  };

  const handleToggleRowSelect = (e: React.MouseEvent, index: number) => {
    e.stopPropagation();
    setSelectedRowIndices((prev) => {
      const next = new Set(prev);
      if (next.has(index)) {
        next.delete(index);
      } else {
        next.add(index);
      }
      return next;
    });
  };

  const handleToggleAllRows = (e?: React.MouseEvent) => {
    if (e) e.stopPropagation();
    setSelectedRowIndices((prev) => {
      const allSelected =
        rows.length > 0 && rows.every((_, i) => prev.has(i));
      if (allSelected) return new Set();
      return new Set(rows.map((_, i) => i));
    });
  };

  function coerceColumnValue(val: unknown, colType: string): unknown {
    if (val === null || val === undefined) return null;
    const ty = colType.toLowerCase();
    const isInt = ty.includes("int") || ty.includes("serial");
    const isFloat =
      ty.includes("float") ||
      ty.includes("double") ||
      ty.includes("real") ||
      ty.includes("numeric") ||
      ty.includes("decimal");
    const isBool = ty.includes("bool");

    if (typeof val === "string") {
      const trimmed = val.trim();
      if (trimmed === "") return null;
      if (isInt) {
        const num = Number(trimmed);
        if (!isNaN(num) && Number.isInteger(num)) return num;
      } else if (isFloat) {
        const num = Number(trimmed);
        if (!isNaN(num)) return num;
      } else if (isBool) {
        if (trimmed.toLowerCase() === "true") return true;
        if (trimmed.toLowerCase() === "false") return false;
      }
    }
    return val;
  }

  const handleSaveRowEdit = async () => {
    if (!selectedDb || !selectedTable || selectedRowIndex === null) return;
    const originalRow = rows[selectedRowIndex];
    if (!originalRow) return;

    setIsSavingRow(true);
    try {
      const pkCol = columns.find((c) => c.primary_key);
      const filter: Record<string, unknown> = {};

      if (pkCol && originalRow[pkCol.name] !== undefined) {
        filter[pkCol.name] = {
          eq: coerceColumnValue(originalRow[pkCol.name], pkCol.type),
        };
      } else {
        let count = 0;
        Object.entries(originalRow).forEach(([k, v]) => {
          if (count < 2 && v !== null && v !== undefined) {
            const colDef = columns.find((c) => c.name === k);
            filter[k] = { eq: colDef ? coerceColumnValue(v, colDef.type) : v };
            count++;
          }
        });
      }

      const updates: Record<string, unknown> = {};
      columns.forEach((col) => {
        const val = rowEditValues[col.name];
        if (val !== originalRow[col.name]) {
          updates[col.name] = coerceColumnValue(val, col.type);
        }
      });

      if (Object.keys(updates).length > 0) {
        await api.updateTableRow(selectedDb, selectedTable, filter, updates);
        setIsDetailsOpen(false);
        setIsInsertModeInPanel(false);
        setSelectedRowIndex(null);
        setRowEditValues({});
        const currentCursor =
          cursorHistory && cursorHistory.length > 0
            ? cursorHistory[cursorHistory.length - 1]
            : null;
        await loadTableData({
          targetCursor: currentCursor,
          reloadSchema: false,
        });
      } else {
        setIsDetailsOpen(false);
        setIsInsertModeInPanel(false);
        setSelectedRowIndex(null);
        setRowEditValues({});
      }
    } catch (err) {
      showAlertDialog(
        err instanceof Error ? err.message : "Failed to update row",
        "Failed to Update Row",
      );
    } finally {
      setIsSavingRow(false);
    }
  };

  const handleInsertRowFromPanel = async () => {
    if (!selectedDb || !selectedTable) return;

    setIsSavingRow(true);
    try {
      const payload: Record<string, unknown> = {};
      columns.forEach((col) => {
        const val = rowEditValues[col.name];
        if (val !== undefined && val !== "" && val !== null) {
          payload[col.name] = coerceColumnValue(val, col.type);
        }
      });

      await api.insertTableRow(selectedDb, selectedTable, payload);
      setIsInsertModeInPanel(false);
      setIsDetailsOpen(false);
      setSelectedRowIndex(null);
      setRowEditValues({});
      await loadTableData({ reloadSchema: false });
    } catch (err) {
      showAlertDialog(
        err instanceof Error ? err.message : "Failed to insert row",
        "Failed to Insert Row",
      );
    } finally {
      setIsSavingRow(false);
    }
  };

  const handleDeleteRow = async () => {
    if (!selectedDb || !selectedTable || !deleteRowTarget) return;

    setIsDeleting(true);
    try {
      const pkCol = columns.find((c) => c.primary_key);
      const filter: Record<string, unknown> = {};

      if (pkCol && deleteRowTarget[pkCol.name] !== undefined) {
        filter[pkCol.name] = {
          eq: coerceColumnValue(deleteRowTarget[pkCol.name], pkCol.type),
        };
      } else {
        let count = 0;
        Object.entries(deleteRowTarget).forEach(([k, v]) => {
          if (count < 2 && v !== null && v !== undefined) {
            const colDef = columns.find((c) => c.name === k);
            filter[k] = { eq: colDef ? coerceColumnValue(v, colDef.type) : v };
            count++;
          }
        });
      }

      await api.deleteTableRow(selectedDb, selectedTable, filter);

      // Optimistically remove deleted row from local state immediately
      if (setRows) {
        if (pkCol && deleteRowTarget[pkCol.name] !== undefined) {
          const targetPk = String(deleteRowTarget[pkCol.name]);
          setRows((prev) =>
            prev.filter((r) => String(r[pkCol.name]) !== targetPk),
          );
        } else {
          setRows((prev) => prev.filter((r) => r !== deleteRowTarget));
        }
      }
      setDeleteRowTarget(null);
      setSelectedRowIndex(null);
      setSelectedRowIndices(new Set());
      setIsDetailsOpen(false);
      setRowEditValues({});
      setInspectorTab("details");
      const currentCursor =
        cursorHistory && cursorHistory.length > 0
          ? cursorHistory[cursorHistory.length - 1]
          : null;
      await loadTableData({ targetCursor: currentCursor, reloadSchema: false });
    } catch (err) {
      showAlertDialog(
        err instanceof Error ? err.message : "Failed to delete row",
        "Failed to Delete Row",
      );
    } finally {
      setIsDeleting(false);
    }
  };

  // Delete Selected Rows (Batch delete)
  const [isDeleteBatchConfirmOpen, setIsDeleteBatchConfirmOpen] =
    useState(false);
  const [isBatchDeleting, setIsBatchDeleting] = useState(false);

  const handleDeleteSelectedRows = async () => {
    if (!selectedDb || !selectedTable || selectedRowIndices.size === 0) return;

    setIsBatchDeleting(true);
    try {
      const pkCol = columns.find((c) => c.primary_key);
      const selectedRows = Array.from(selectedRowIndices)
        .map((idx) => rows[idx])
        .filter(Boolean);

      if (pkCol) {
        const pkValues = selectedRows
          .map((r) => coerceColumnValue(r[pkCol.name], pkCol.type))
          .filter((v) => v !== undefined && v !== null);

        if (pkValues.length > 0) {
          await api.deleteTableRow(selectedDb, selectedTable, {
            [pkCol.name]: { in: pkValues },
          });
        }
      } else {
        // Fallback: delete rows sequentially when no primary key is defined
        for (const row of selectedRows) {
          const filter: Record<string, unknown> = {};
          let count = 0;
          Object.entries(row).forEach(([k, v]) => {
            if (count < 2 && v !== null && v !== undefined) {
              const colDef = columns.find((c) => c.name === k);
              filter[k] = {
                eq: colDef ? coerceColumnValue(v, colDef.type) : v,
              };
              count++;
            }
          });
          if (Object.keys(filter).length > 0) {
            await api.deleteTableRow(selectedDb, selectedTable, filter);
          }
        }
      }

      // Optimistically remove deleted rows from local state immediately
      const indicesToDelete = new Set(selectedRowIndices);
      if (setRows) {
        if (pkCol) {
          const pkSet = new Set(selectedRows.map((r) => String(r[pkCol.name])));
          setRows((prev) =>
            prev.filter((r) => !pkSet.has(String(r[pkCol.name]))),
          );
        } else {
          setRows((prev) => prev.filter((_, idx) => !indicesToDelete.has(idx)));
        }
      }
      setIsDeleteBatchConfirmOpen(false);
      setSelectedRowIndices(new Set());
      setSelectedRowIndex(null);
      const currentCursor =
        cursorHistory && cursorHistory.length > 0
          ? cursorHistory[cursorHistory.length - 1]
          : null;
      await loadTableData({ targetCursor: currentCursor, reloadSchema: false });
    } catch (err) {
      showAlertDialog(
        err instanceof Error ? err.message : "Failed to delete selected rows",
        "Failed to Delete Selected Rows",
      );
    } finally {
      setIsBatchDeleting(false);
    }
  };

  return {
    isDetailsOpen,
    setIsDetailsOpen,
    inspectorTab,
    setInspectorTab,
    selectedRowIndex,
    setSelectedRowIndex,
    selectedRowIndices,
    setSelectedRowIndices,
    rowEditValues,
    setRowEditValues,
    isSavingRow,
    isInsertModeInPanel,
    setIsInsertModeInPanel,
    deleteRowTarget,
    setDeleteRowTarget,
    isDeleting,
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
  };
}
