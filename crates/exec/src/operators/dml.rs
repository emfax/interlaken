//! `Insert`, `Update` and `Delete`: write through the row layer (ADR-0026).
//!
//! Writes go into the transaction's buffer as input batches arrive, one
//! row-layer batch call per input batch (`rows::insert_many`,
//! `update_many`, `delete_many`), which reads every constraint-check key
//! of the batch in one storage call and otherwise behaves exactly like
//! writing its rows one at a time; the
//! input never sees them, because reads hide the current statement's writes
//! (Halloween protection), while constraint checks see them, so a statement
//! cannot insert one key twice. An update or delete changes each target row
//! once, for the first input row that identifies it, and evaluates new
//! values only for those rows. `RETURNING` is evaluated over the written
//! rows (new values for insert and update, old values for delete).

use std::collections::HashSet;

use arrow_array::{BooleanArray, RecordBatch};
use arrow_schema::SchemaRef;
use futures::StreamExt;
use interlaken_ir::interp::{Datum, RowKey};
use interlaken_ir::{Expr, Type};
use interlaken_storage::catalog::TableDef as StoredTable;
use interlaken_storage::encoding::{ColumnType, Datum as Stored};
use interlaken_storage::rows;

use super::pull::{Pull, batch, into_stream};
use super::scan::to_stored;
use crate::closure::Maintainer;
use crate::columnar::{build_array, typed_datum_at};
use crate::error::ExecError;
use crate::exec::{BatchStream, ExecContext, compile_over, execute};
use crate::kernels::CompiledExpr;
use crate::memory::{Reservation, key_bytes};
use crate::physical::{Dml, Physical};
use crate::references::{Recorded, ReferencePlan};

/// What a DML operator does to each target row.
enum Write {
    /// Insert rows whose input columns fill these table columns.
    Insert(Vec<usize>),
    /// Update target rows (input positions of their columns) with new values.
    Update(Vec<usize>, Vec<(usize, CompiledExpr)>),
    /// Delete target rows (input positions of their columns).
    Delete(Vec<usize>),
}

/// A DML statement in progress.
struct DmlState {
    /// The write.
    write: Write,
    /// The input.
    input: BatchStream,
    /// The context.
    ctx: ExecContext,
    /// The IR target table.
    table: std::sync::Arc<interlaken_ir::catalog::TableDef>,
    /// The stored table, looked up on the first pull.
    stored: Option<StoredTable>,
    /// Primary keys of the target rows already changed by this statement.
    changed: HashSet<RowKey>,
    /// The memory held by `changed`.
    memory: Reservation,
    /// The compiled `RETURNING` expressions, over the target row.
    returning: Vec<CompiledExpr>,
    /// The column types of the target table.
    types: Vec<Type>,
    /// The output schema.
    schema: SchemaRef,
    /// For an edges table, keeps its closure tables up to date.
    closure: Option<Maintainer>,
    /// The foreign keys involving the table, which the writes must satisfy.
    references: Option<std::sync::Arc<ReferencePlan>>,
    /// The keys this batch's writes must be checked for.
    recorded: Recorded,
    /// Whether this operator has told the statement's checks it finished.
    finished: bool,
}

/// Convert a row to its stored form.
fn stored_row(row: &[Datum]) -> Result<Vec<Stored>, ExecError> {
    row.iter()
        .map(|d| to_stored(d).ok_or_else(|| ExecError::Unsupported(format!("storing {d:?}"))))
        .collect()
}

/// Convert a whole table row to its stored form, for columns of `types`.
///
/// Arrow carries `jsonb` as text, so text bound for a `jsonb` column (or
/// array elements) is stored as `jsonb`.
fn stored_table_row(row: &[Datum], types: &[ColumnType]) -> Result<Vec<Stored>, ExecError> {
    Ok(stored_row(row)?
        .into_iter()
        .zip(types)
        .map(|(value, ty)| as_column_type(value, *ty))
        .collect())
}

/// Return `value` as a value of column type `ty` where Arrow lost the distinction.
fn as_column_type(value: Stored, ty: ColumnType) -> Stored {
    match (value, ty) {
        (Stored::Text(s), ColumnType::Jsonb) => Stored::Jsonb(s),
        (Stored::Array(items), ColumnType::Array(element)) => Stored::Array(
            items
                .into_iter()
                .map(|item| as_column_type(item, element.column_type()))
                .collect(),
        ),
        (value, _) => value,
    }
}

/// Collect `items` up to the first error, returning that error separately.
///
/// Rows are written a batch at a time, but a row that fails to convert must
/// fail the statement only after the rows before it were written, as if
/// each were written in turn: their own errors come first.
fn until_error<T>(
    items: impl IntoIterator<Item = Result<T, ExecError>>,
) -> (Vec<T>, Result<(), ExecError>) {
    let mut out = Vec::new();
    for item in items {
        match item {
            Ok(item) => out.push(item),
            Err(e) => return (out, Err(e)),
        }
    }
    (out, Ok(()))
}

impl DmlState {
    /// Return the target rows of a batch (whole table rows of `types`), one per input row.
    fn target_rows(
        b: &RecordBatch,
        key: &[usize],
        types: &[Type],
    ) -> Result<Vec<Vec<Datum>>, ExecError> {
        (0..b.num_rows())
            .map(|r| {
                key.iter()
                    .zip(types)
                    .map(|(&p, ty)| typed_datum_at(b.column(p).as_ref(), r, &ty.data))
                    .collect()
            })
            .collect()
    }

    /// Return the input rows whose target rows this statement has not changed yet, marking them.
    fn first_occurrences(&mut self, rows: &[Vec<Datum>]) -> Result<Vec<usize>, ExecError> {
        let pk: Vec<usize> = self
            .table
            .primary_key
            .iter()
            .map(|c| usize::try_from(c.get()).expect("column id"))
            .collect();
        let mut first = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let key = RowKey(if pk.is_empty() {
                row.clone()
            } else {
                pk.iter().map(|&c| row[c].clone()).collect()
            });
            if !self.changed.contains(&key) {
                let replaced = self.memory.reserve_entry::<RowKey>(
                    self.changed.len(),
                    self.changed.capacity(),
                    key_bytes(&key),
                )?;
                self.changed.insert(key);
                self.memory.shrink(replaced);
                first.push(i);
            }
        }
        Ok(first)
    }

    /// Apply the write to one input batch and return the rows `RETURNING` sees.
    async fn apply(&mut self, b: &RecordBatch) -> Result<Vec<Vec<Datum>>, ExecError> {
        let stored = self.stored.clone().expect("looked up");
        let stored = &stored;
        let txn = &self.ctx.txn.clone();
        let width = self.table.columns.len();
        let pk_of = |row: &[Datum]| -> Result<Vec<Stored>, ExecError> {
            stored_row(
                &stored
                    .primary_key()
                    .iter()
                    .map(|&c| row[c].clone())
                    .collect::<Vec<_>>(),
            )
        };
        let ir_types = self.types.clone();
        let mut written = Vec::new();
        match &mut self.write {
            Write::Insert(columns) => {
                let types = stored.types();
                let (rows, failure) = until_error((0..b.num_rows()).map(|r| {
                    let mut row = vec![Datum::Null; width];
                    for (k, &c) in columns.iter().enumerate() {
                        row[c] = typed_datum_at(b.column(k).as_ref(), r, &ir_types[c].data)?;
                    }
                    let encoded = stored_table_row(&row, &types)?;
                    Ok((row, encoded))
                }));
                let (rows, encoded): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
                rows::insert_many(txn, stored, encoded).await?;
                failure?;
                if let Some(c) = &mut self.closure {
                    for row in &rows {
                        c.record(None, Some(row))?;
                    }
                }
                if let Some(r) = &self.references {
                    for row in &rows {
                        r.record(None, Some(row), &mut self.recorded)?;
                    }
                }
                written = rows;
            }
            Write::Delete(key) => {
                let key = key.clone();
                let targets = Self::target_rows(b, &key, &ir_types)?;
                let first = self.first_occurrences(&targets)?;
                let (keys, failure) = until_error(first.iter().map(|&i| pk_of(&targets[i])));
                let deleted = rows::delete_many(txn, stored, &keys).await?;
                failure?;
                for (&i, deleted) in first.iter().zip(deleted) {
                    if deleted {
                        if let Some(c) = &mut self.closure {
                            c.record(Some(&targets[i]), None)?;
                        }
                        if let Some(r) = &self.references {
                            r.record(Some(&targets[i]), None, &mut self.recorded)?;
                        }
                        written.push(targets[i].clone());
                    }
                }
            }
            Write::Update(key, _) => {
                let key = key.clone();
                let targets = Self::target_rows(b, &key, &ir_types)?;
                let selected = self.first_occurrences(&targets)?;
                // New values are computed only for the rows actually updated.
                let mask: BooleanArray = (0..b.num_rows())
                    .map(|i| Some(selected.binary_search(&i).is_ok()))
                    .collect();
                let chosen = arrow_select::filter::filter_record_batch(b, &mask)?;
                let Write::Update(_, assignments) = &mut self.write else {
                    unreachable!("matched above")
                };
                let values = assignments
                    .iter_mut()
                    .map(|(c, e)| Ok((*c, e.eval(chosen.columns(), chosen.num_rows())?)))
                    .collect::<Result<Vec<_>, ExecError>>()?;
                let types = stored.types();
                let (updates, failure) = until_error(selected.iter().enumerate().map(|(k, &i)| {
                    let old = &targets[i];
                    let mut new = old.clone();
                    for (c, array) in &values {
                        new[*c] = typed_datum_at(array.as_ref(), k, &ir_types[*c].data)?;
                    }
                    let encoded = stored_table_row(&new, &types)?;
                    Ok((new, (pk_of(old)?, encoded)))
                }));
                let (rows, updates): (Vec<_>, Vec<_>) = updates.into_iter().unzip();
                let replaced = rows::update_many(txn, stored, updates).await?;
                failure?;
                for ((new, replaced), &i) in rows.into_iter().zip(replaced).zip(&selected) {
                    if replaced {
                        if let Some(c) = &mut self.closure {
                            c.record(Some(&targets[i]), Some(&new))?;
                        }
                        if let Some(r) = &self.references {
                            r.record(Some(&targets[i]), Some(&new), &mut self.recorded)?;
                        }
                        written.push(new);
                    }
                }
            }
        }
        if let Some(c) = &mut self.closure {
            c.apply(txn).await?;
        }
        if self.references.is_some() {
            let recorded = std::mem::take(&mut self.recorded);
            self.ctx.constraints.check_batch(txn, recorded).await?;
        }
        Ok(written)
    }

    /// Evaluate `RETURNING` over written rows.
    fn returning(&mut self, written: &[Vec<Datum>]) -> Result<RecordBatch, ExecError> {
        if self.returning.is_empty() {
            return batch(&self.schema, Vec::new(), written.len());
        }
        let columns = self
            .types
            .iter()
            .enumerate()
            .map(|(c, ty)| {
                build_array(
                    &ty.data,
                    &written.iter().map(|r| r[c].clone()).collect::<Vec<_>>(),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let out = self
            .returning
            .iter_mut()
            .map(|e| e.eval(&columns, written.len()))
            .collect::<Result<Vec<_>, _>>()?;
        batch(&self.schema, out, written.len())
    }
}

impl Pull for DmlState {
    /// Write one input batch per pull and return its `RETURNING` rows.
    async fn next(&mut self) -> Result<Option<RecordBatch>, ExecError> {
        if self.stored.is_none() {
            let name = self.table.name.joined();
            self.stored = Some(
                interlaken_storage::catalog::table(&self.ctx.txn, &name)
                    .await?
                    .ok_or_else(|| ExecError::Catalog(format!("table {name} is not stored")))?,
            );
        }
        let Some(b) = self.input.next().await else {
            // This operator's rows are all written. The statement's last DML
            // operator runs the cascades and rechecks what failed on the way.
            if !self.finished {
                self.finished = true;
                let constraints = self.ctx.constraints.clone();
                constraints.finish(&self.ctx).await?;
            }
            return Ok(None);
        };
        let written = self.apply(&b?).await?;
        self.returning(&written).map(Some)
    }
}

/// The DML operation of a physical node.
pub(crate) enum DmlKind<'a> {
    /// An insert filling these table columns.
    Insert(&'a [usize]),
    /// An update of the target row at these input positions.
    Update(&'a [usize], &'a [(usize, Expr)]),
    /// A delete of the target row at these input positions.
    Delete(&'a [usize]),
}

/// Start a DML statement producing `node`'s `RETURNING` rows.
pub(crate) fn dml(
    node: &Physical,
    dml: &Dml,
    kind: DmlKind<'_>,
    ctx: &ExecContext,
) -> Result<BatchStream, ExecError> {
    let types: Vec<Type> = dml.table.columns.iter().map(|c| c.ty.clone()).collect();
    let returning = dml
        .returning
        .iter()
        .map(|e| compile_over(e, &dml.target, &types, ctx))
        .collect::<Result<_, _>>()?;
    let write = match kind {
        DmlKind::Insert(columns) => Write::Insert(columns.to_vec()),
        DmlKind::Update(key, assignments) => Write::Update(
            key.to_vec(),
            assignments
                .iter()
                .map(|(c, e)| {
                    Ok((
                        *c,
                        compile_over(e, &dml.input.layout, &dml.input.types, ctx)?,
                    ))
                })
                .collect::<Result<_, ExecError>>()?,
        ),
        DmlKind::Delete(key) => Write::Delete(key.to_vec()),
    };
    let references = dml.references.clone();
    ctx.constraints.enter(references.as_deref(), || {
        ctx.reserve(node, "ForeignKeyChecks")
    });
    Ok(into_stream(DmlState {
        write,
        input: execute(&dml.input, ctx),
        ctx: ctx.clone(),
        table: dml.table.clone(),
        stored: None,
        changed: HashSet::new(),
        memory: ctx.reserve(node, "ModifyTable"),
        returning,
        types,
        schema: node.schema.clone(),
        closure: dml
            .closure
            .clone()
            .map(|plan| Maintainer::new(plan, ctx.reserve(node, "ClosureMaintenance"))),
        references,
        recorded: Recorded::default(),
        finished: false,
    }))
}
