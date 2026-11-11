//! VDBE bytecode maintenance for materialized views.
//!
//! This is the execution half of the IVM engine rewrite: the DBSP circuit
//! remains the logical description of a view, but all row-level evaluation is
//! compiled to a VDBE program so that view maintenance shares the exact
//! expression, comparison, affinity, and NULL semantics of regular query
//! execution instead of re-implementing them.
//!
//! A maintenance program emits each node of the view's operator DAG once, in
//! topological order. Every node reads its inputs' deltas (rows of identity,
//! values and a signed weight) and writes its own delta to an ephemeral
//! table. The program ends by merging the root's delta into the view's btree,
//! whose records are the row values followed by the row's weight.
//!
//! A delta is an unordered z-set. Before a delta is merged into any state
//! (the view, aggregate state, set-operation counts, or an arrangement), it
//! is consolidated: equal rows are summed and rows whose weights cancel are
//! dropped (see `consolidate_delta`). So no merge depends on the order in which
//! the transaction captured its changes.
//!
//! Programs are built with [`ProgramBuilder::new_for_subprogram`], so they
//! emit no transaction instructions and their `Halt` does not commit: they
//! always run inside an already-open write transaction — at statement
//! completion (or before an in-statement view read), or inside the CREATE
//! MATERIALIZED VIEW statement for initial population.

use crate::alloc::StatementAllocationSite;
use crate::ast;
use crate::namespace::NamespaceRef;
use rustc_hash::FxHashMap;

use crate::incremental::dag;
use crate::namespace::NamespaceId;
use crate::namespace::Qualifiers;
use crate::schema::{BTreeTable, Index, Schema};
use crate::security::roles::RoleId;
use crate::sync::Arc;
use crate::translate::emitter::Resolver;
use crate::translate::expr::WalkControl;
use crate::translate::{build_program, new_program_builder};
use crate::util::walk_select_expressions;
use crate::vdbe::builder::{ProgramBuilder, ProgramBuilderOpts};
use crate::vdbe::{PrepareContext, PreparedProgram, Program};
use crate::{Connection, LimboError, QueryMode, Result, SymbolTable};

mod stream;

mod consolidate;
use consolidate::consolidate_delta;

mod binding;

mod sink;
use sink::{emit_terminal_delta, ViewSink};

mod output;
use output::{MaintenanceNode, NodeOutput};

mod source;
use source::{materialize_node_output, scan_node_output};

mod join;
use join::{emit_inner_join, emit_semi_or_anti_join, JoinContract};

mod aggregate;
use aggregate::emit_group_aggregate;

mod set_op;
use set_op::emit_set_op;

mod plan;
pub(crate) use plan::{plan_view, MaintenancePlan};

mod delta_cursor;
pub use delta_cursor::DeltaCursor;

mod linear;
use linear::{emit_alias, emit_filter, emit_pad, emit_project};

mod members;

mod arrangement;
use arrangement::publish_node_output;

mod top_k;
use top_k::emit_top_k;

mod fixpoint;
use fixpoint::emit_fixpoint;

/// What the maintenance program reads as its input relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MaintenanceInput {
    /// The transaction's captured delta for the view's base table:
    /// rows are (rowid, base column values..., weight).
    TransactionDelta,
    /// A full scan of the base table with an implicit weight of +1 per row.
    /// Used for initial population at CREATE MATERIALIZED VIEW time.
    BaseTable,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MaintenanceProgramCacheKey {
    view_name: String,
    schema_version: u32,
    root_page: i64,
    num_columns: usize,
    input: MaintenanceInput,
}

/// Per-connection prepared maintenance programs, invalidated by the schema
/// cookie and normal prepared-statement context generation.
pub(crate) struct MaintenanceProgramCache {
    entries: crate::sync::RwLock<FxHashMap<MaintenanceProgramCacheKey, Arc<PreparedProgram>>>,
    refusals: crate::sync::RwLock<RefusalCache>,
}

/// Each view's planning refusal per schema version, with the context it was planned in.
type RefusalCache = FxHashMap<(String, u32), (PrepareContext, Option<String>)>;

impl MaintenanceProgramCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: crate::sync::RwLock::new(FxHashMap::default()),
            refusals: crate::sync::RwLock::new(FxHashMap::default()),
        }
    }

    fn refusal(&self, key: &(String, u32), connection: &Connection) -> Option<Option<String>> {
        self.refusals
            .read()
            .get(key)
            .filter(|(context, _)| context.matches_connection(connection))
            .map(|(_, refusal)| refusal.clone())
    }

    fn insert_refusal(&self, key: (String, u32), connection: &Connection, refusal: Option<String>) {
        let mut refusals = self.refusals.write();
        refusals.retain(|existing, _| existing.1 == key.1);
        refusals.insert(key, (PrepareContext::from_connection(connection), refusal));
    }

    fn get(
        &self,
        key: &MaintenanceProgramCacheKey,
        connection: &Connection,
    ) -> Option<Arc<PreparedProgram>> {
        self.entries
            .read()
            .get(key)
            .filter(|program| program.is_compatible_with(connection))
            .cloned()
    }

    fn insert(&self, key: MaintenanceProgramCacheKey, program: Arc<PreparedProgram>) {
        let mut entries = self.entries.write();
        entries.retain(|existing, _| existing.schema_version == key.schema_version);
        entries.insert(key, program);
    }
}

pub(crate) fn compile_maintenance_program(
    view_name: &str,
    select: &ast::Select,
    view_root_page: i64,
    num_view_columns: usize,
    input: MaintenanceInput,
    schema: &Schema,
    connection: &Arc<Connection>,
) -> Result<Program> {
    let key = MaintenanceProgramCacheKey {
        view_name: view_name.to_string(),
        schema_version: schema.schema_version,
        root_page: view_root_page,
        num_columns: num_view_columns,
        input,
    };
    if let Some(prepared) = connection.maintenance_program_cache.get(&key, connection) {
        return Ok(Program::from_prepared(prepared));
    }
    let compiler = MaintenanceCompiler {
        view_name,
        schema,
        connection,
    };
    let sink = ViewSink {
        root_page: view_root_page,
        num_columns: num_view_columns,
        indexes: schema
            .get_indices(crate::namespace::NamespaceId::ROOT, view_name)
            .cloned()
            .collect(),
    };
    let program = compiler
        .build_plan(select)
        .and_then(|plan| compiler.compile_plan(&plan, input, &sink))
        .map_err(|e| match e {
            LimboError::ParseError(msg) => LimboError::ParseError(format!(
                "materialized view '{view_name}' cannot be maintained: {msg}"
            )),
            e => e,
        })?;
    connection
        .maintenance_program_cache
        .insert(key, program.prepared().clone());
    Ok(program)
}

#[cfg(feature = "test_helper")]
impl Connection {
    /// For each column of materialized view `view_name`: the name of the
    /// collation under which maintenance chose the value the column shows
    /// among several values that compare equal, or `None` when the value is
    /// exact.
    ///
    /// SQL leaves that choice open: under NOCASE, a GROUP BY key or a MIN may
    /// show 'a' or 'A', and a fresh query shows whichever its plan meets
    /// first. A view shows the smallest under BINARY instead. A tool that
    /// checks a view against a fresh run of its definition may accept, in
    /// such a column only, any value equal to the expected one under the
    /// named collation.
    pub fn materialized_view_chosen_value_collations(
        self: &Arc<Self>,
        view_name: &str,
    ) -> Result<Vec<Option<String>>> {
        let schema = self.schema.read().clone();
        let (namespace, name) = schema.demangle_name(view_name);
        let view = schema
            .get_materialized_view(namespace, name)
            .ok_or_else(|| {
                LimboError::InvalidArgument(format!("no such materialized view: {view_name}"))
            })?;
        let select = view.lock().select_stmt.clone();
        let plan = MaintenanceCompiler {
            view_name,
            schema: &schema,
            connection: self,
        }
        .build_plan(&select)?;
        Ok(plan
            .chosen_value_collations()
            .into_iter()
            .map(|chosen| chosen.map(|chosen| chosen.name()))
            .collect())
    }
}

/// Why this engine cannot maintain the view, when it cannot.
///
/// A database written by another engine can hold a view whose definition this
/// engine refuses. The database still opens and writes to the view's inputs
/// succeed: they leave the view's rows as they are, and every read of the view
/// fails with this reason.
pub(crate) fn maintenance_refusal(
    view_name: &str,
    select: &ast::Select,
    schema: &Schema,
    connection: &Arc<Connection>,
) -> Result<Option<String>> {
    let compiler = MaintenanceCompiler {
        view_name,
        schema,
        connection,
    };
    cached_refusal(view_name, schema.schema_version, connection, || {
        compiler.with_view_resolver(|namespace, name, resolver| {
            plan_refusal(view_name, namespace, name, select, resolver, connection)
        })
    })
}

fn cached_refusal(
    view_name: &str,
    schema_version: u32,
    connection: &Arc<Connection>,
    refusal: impl FnOnce() -> Result<Option<String>>,
) -> Result<Option<String>> {
    let key = (view_name.to_string(), schema_version);
    if let Some(refusal) = connection
        .maintenance_program_cache
        .refusal(&key, connection)
    {
        return Ok(refusal);
    }
    let refusal = refusal()?;
    connection
        .maintenance_program_cache
        .insert_refusal(key, connection, refusal.clone());
    Ok(refusal)
}

/// [`maintenance_refusal`] as the error of a statement that reads the view.
pub(crate) fn refuse_unmaintained_view_read(
    namespace: NamespaceRef,
    name: &str,
    select: &ast::Select,
    schema_version: u32,
    resolver: &Resolver,
    connection: &Arc<Connection>,
) -> Result<()> {
    let view_name = crate::namespace::mangle_name(namespace.id, name);
    match cached_refusal(&view_name, schema_version, connection, || {
        plan_refusal(&view_name, namespace, name, select, resolver, connection)
    })? {
        Some(refusal) => Err(LimboError::ParseError(refusal)),
        None => Ok(()),
    }
}

fn plan_refusal(
    view_name: &str,
    namespace: NamespaceRef,
    name: &str,
    select: &ast::Select,
    resolver: &Resolver,
    connection: &Arc<Connection>,
) -> Result<Option<String>> {
    match plan_in_view_scope(view_name, namespace, name, select, resolver, connection) {
        Ok(_) => Ok(None),
        // The function can be registered again at the next open. The view must
        // be correct then, so writes to its inputs fail until that time.
        Err(LimboError::ParseError(_)) if calls_missing_function(select, resolver)? => Ok(None),
        Err(LimboError::ParseError(msg)) => Ok(Some(format!(
            "materialized view '{view_name}' cannot be maintained: {msg}"
        ))),
        Err(e) => Err(e),
    }
}

fn calls_missing_function(select: &ast::Select, resolver: &Resolver) -> Result<bool> {
    let mut missing = false;
    walk_select_expressions(select, &mut |expr| {
        let (name, arg_count) = match expr {
            ast::Expr::FunctionCall { name, args, .. } => (name, args.len()),
            ast::Expr::FunctionCallStar { name, .. } => (name, 0),
            _ => return Ok(WalkControl::Continue),
        };
        missing |= matches!(
            resolver.resolve_function(name.as_str(), arg_count),
            Ok(None)
        );
        Ok(WalkControl::Continue)
    })?;
    Ok(missing)
}

/// Re-planning for maintenance must resolve the view's unqualified table names
/// the same way CREATE did: within the view's own database, never through a
/// TEMP table that happens to share a source table's name (#9456).
fn plan_in_view_scope(
    view_name: &str,
    namespace: NamespaceRef,
    name: &str,
    select: &ast::Select,
    resolver: &Resolver,
    connection: &Arc<Connection>,
) -> Result<MaintenancePlan> {
    resolver.with_view_scope(namespace, name.to_string(), || {
        plan_view(view_name, select, resolver, connection)
    })
}

/// The compiler of the maintenance programs of one materialized view: the
/// view, and the schema and the connection that the programs compile
/// against.
struct MaintenanceCompiler<'a> {
    view_name: &'a str,
    schema: &'a Schema,
    connection: &'a Arc<Connection>,
}

impl MaintenanceCompiler<'_> {
    /// Build the bound maintenance plan with a transient connection resolver.
    fn build_plan(&self, select: &ast::Select) -> Result<MaintenancePlan> {
        self.with_view_resolver(|namespace, name, resolver| {
            plan_in_view_scope(
                self.view_name,
                namespace,
                name,
                select,
                resolver,
                self.connection,
            )
        })
    }

    /// Calls `f` with the namespace and the name of the view, and with a
    /// resolver for the names in its definition.
    fn with_view_resolver<T>(
        &self,
        f: impl FnOnce(NamespaceRef, &str, &Resolver) -> Result<T>,
    ) -> Result<T> {
        let syms = self.connection.syms.read();
        let qualifiers = self.connection.qualifiers(self.schema);
        let resolver = self.resolver(&qualifiers, &syms);
        // Materialized views always live in main.
        let (namespace, name) = self.schema.demangle_name(self.view_name);
        f(
            NamespaceRef {
                database_id: crate::MAIN_DB_ID,
                id: namespace,
            },
            name,
            &resolver,
        )
    }

    /// Compiles the program that applies `input` to the view with `plan` and
    /// writes the change of the view into `sink`.
    fn compile_plan(
        &self,
        plan: &MaintenancePlan,
        input: MaintenanceInput,
        sink: &ViewSink,
    ) -> Result<Program> {
        let mut program = new_program_builder(
            self.connection,
            StatementAllocationSite::ProgramBuilder,
            || {
                ProgramBuilder::new_for_subprogram(
                    QueryMode::Normal,
                    self.schema.ident_rules(),
                    None,
                    ProgramBuilderOpts {
                        num_cursors: 13,
                        approx_num_insns: 128 + 64 * sink.num_columns,
                        approx_num_labels: 48,
                    },
                    self.connection.mvcc_enabled(),
                    0,
                )
            },
        )?;
        program.flags.set_maintains_view(true);
        program.prologue();
        self.emit_plan_to_sink(&mut program, plan, input, sink)?;
        program.epilogue(self.schema);
        build_program(
            program,
            self.connection,
            false,
            "materialized view DAG maintenance",
        )
    }

    /// Emits the nodes of `plan`, and writes the change of the root node
    /// into `sink`.
    fn emit_plan_to_sink(
        &self,
        program: &mut ProgramBuilder,
        plan: &MaintenancePlan,
        input: MaintenanceInput,
        sink: &ViewSink,
    ) -> Result<()> {
        let view_name = self.view_name;
        let node_output = self.emit_plan_nodes(program, plan, input)?;
        let root = plan.dag().root;
        let stream = materialize_node_output(program, view_name, root, &node_output, input)?;
        let stream = consolidate_delta(program, &format!("{view_name}_sink_input"), &stream)?;
        emit_terminal_delta(program, view_name, &stream, sink)
    }

    /// Emit every node once in DAG topological order.
    ///
    /// The output table is keyed by [`dag::NodeId`], making fan-out explicit:
    /// downstream nodes consume the already-compiled [`NodeOutput`] of each
    /// declared input rather than recursively re-emitting its subtree.
    ///
    /// The nodes of a recursive CTE's recursive arm are emitted by their
    /// fixpoint, which runs them once per round.
    fn emit_plan_nodes(
        &self,
        program: &mut ProgramBuilder,
        plan: &MaintenancePlan,
        input: MaintenanceInput,
    ) -> Result<NodeOutput> {
        let dag = plan.dag();
        let Self {
            view_name,
            schema,
            connection,
        } = *self;
        let syms = connection.syms.read();
        let qualifiers = connection.qualifiers(schema);
        // Each operator gets its own resolver, so its expression cache starts empty.
        let new_resolver = || self.resolver(&qualifiers, &syms);
        let mut in_recursive_arm = vec![false; dag.nodes.len()];
        for node in &dag.nodes {
            if let dag::OpNode::Fixpoint {
                inputs: [_, step],
                body_start,
            } = node
            {
                in_recursive_arm[*body_start..=*step].fill(true);
            }
        }
        let mut outputs: Vec<Option<NodeOutput>> = vec![None; dag.nodes.len()];
        for node_id in 0..dag.nodes.len() {
            if in_recursive_arm[node_id] {
                continue;
            }
            outputs[node_id] = Some(emit_node(
                program,
                view_name,
                plan,
                node_id,
                &outputs,
                input,
                schema,
                &new_resolver,
            )?);
        }

        outputs[dag.root].take().ok_or_else(|| {
            LimboError::InternalError(format!(
                "maintenance DAG root node {} was not compiled",
                dag.root
            ))
        })
    }

    /// A resolver for the expressions of a maintenance program: the
    /// connection's catalog, the internal dialect, and the rights of the
    /// superuser.
    fn resolver<'r>(&'r self, qualifiers: &'r Qualifiers, syms: &'r SymbolTable) -> Resolver<'r> {
        let connection = self.connection;
        Resolver::new(
            self.schema,
            connection.database_schemas(),
            &connection.temp.database,
            connection.attached_databases(),
            qualifiers,
            syms,
            connection.experimental_custom_types_enabled(),
            connection.get_dqs_dml().into(),
            connection.dialect().get_internal_dialect(),
            None,
            RoleId::SUPERUSER,
            crate::statement::StatementOrigin::InternalHelper,
        )
    }
}

/// Emit one node from its inputs' outputs and publish its output.
#[expect(clippy::too_many_arguments)]
fn emit_node<'r>(
    program: &mut ProgramBuilder,
    view_name: &str,
    plan: &MaintenancePlan,
    node_id: dag::NodeId,
    outputs: &[Option<NodeOutput>],
    input: MaintenanceInput,
    schema: &Schema,
    new_resolver: &dyn Fn() -> Resolver<'r>,
) -> Result<NodeOutput> {
    let dag = plan.dag();
    let node = MaintenanceNode {
        view_name,
        state: plan.operator_states().for_node(node_id)?,
    };
    // The delta stream of input `upstream_id` of a node of kind `kind`.
    let input_stream = |program: &mut ProgramBuilder, kind: &str, upstream_id| {
        let upstream = compiled_input(outputs, kind, node_id, upstream_id)?;
        materialize_node_output(program, view_name, upstream_id, upstream, input)
    };
    {
        let output = match &dag.nodes[node_id] {
            dag::OpNode::Scan { .. } => scan_node_output(dag, node_id, node.output(), schema)?,
            dag::OpNode::RecursiveInput { .. } => {
                return Err(LimboError::InternalError(format!(
                    "recursive CTE input {node_id} was emitted outside its fixpoint"
                )))
            }
            dag::OpNode::Fixpoint { .. } => {
                emit_fixpoint(program, node, plan, outputs, input, schema, new_resolver)?
            }
            dag::OpNode::Filter {
                input: upstream,
                predicate,
            } => {
                let upstream = input_stream(program, "filter", *upstream)?;
                emit_filter(program, node, &upstream, predicate, &mut new_resolver())?
            }
            dag::OpNode::Project {
                input: upstream,
                projections,
            } => {
                let upstream = input_stream(program, "project", *upstream)?;
                emit_project(program, node, &upstream, projections, &mut new_resolver())?
            }
            dag::OpNode::Alias {
                input: upstream, ..
            } => {
                let upstream = input_stream(program, "alias", *upstream)?;
                emit_alias(program, node, &upstream)?
            }
            dag::OpNode::Join { inputs, on, kind } => {
                let declared_inputs = [
                    compiled_input(outputs, "join", node_id, inputs[0])?,
                    compiled_input(outputs, "join", node_id, inputs[1])?,
                ];
                let contract = JoinContract::from_outputs(declared_inputs, on)?;
                match kind {
                    dag::JoinKind::Inner => {
                        emit_inner_join(program, node, &contract, input, &mut new_resolver())?
                    }
                    dag::JoinKind::Semi | dag::JoinKind::Anti | dag::JoinKind::Mark { .. } => {
                        emit_semi_or_anti_join(
                            program,
                            node,
                            *kind,
                            &contract,
                            input,
                            schema,
                            &mut new_resolver(),
                        )?
                    }
                }
            }
            dag::OpNode::Pad {
                input: upstream,
                before,
                ..
            } => {
                let upstream = input_stream(program, "pad", *upstream)?;
                emit_pad(program, node, &upstream, before)?
            }
            dag::OpNode::SetOp {
                inputs: set_inputs,
                operators,
                prefix_len,
                key_columns,
                ..
            } => {
                let mut channels = Vec::with_capacity(set_inputs.len());
                for upstream_id in set_inputs {
                    channels.push(input_stream(program, "set-op", *upstream_id)?);
                }
                emit_set_op(
                    program,
                    node,
                    &channels,
                    operators,
                    *prefix_len,
                    key_columns,
                    schema,
                )?
            }
            dag::OpNode::Aggregate {
                input: upstream,
                group_exprs,
                group_keys,
                aggregates,
                multiset_keys,
                scalar,
                ..
            } => {
                let upstream = input_stream(program, "aggregate", *upstream)?;
                emit_group_aggregate(
                    program,
                    node,
                    &upstream,
                    group_exprs,
                    group_keys,
                    aggregates,
                    multiset_keys,
                    *scalar,
                    input,
                    schema,
                    &mut new_resolver(),
                )?
            }
            dag::OpNode::TopK {
                input: upstream,
                sort_keys,
                limit,
                offset,
            } => {
                let upstream = input_stream(program, "top-k", *upstream)?;
                emit_top_k(program, node, &upstream, sort_keys, *limit, *offset, schema)?
            }
        };
        publish_node_output(program, node, output, input, schema)
    }
}

/// The output of input `upstream_id` of DAG node `node_id`, a node of kind
/// `kind`. Inputs have smaller ids than the node, so the loop of
/// [`MaintenanceCompiler::emit_plan_nodes`] has compiled them already.
fn compiled_input<'o>(
    outputs: &'o [Option<NodeOutput>],
    kind: &str,
    node_id: dag::NodeId,
    upstream_id: dag::NodeId,
) -> Result<&'o NodeOutput> {
    outputs[upstream_id].as_ref().ok_or_else(|| {
        LimboError::InternalError(format!(
            "{kind} DAG node {node_id} input {upstream_id} was not compiled"
        ))
    })
}

/// The hidden table `table_name` of view `view_name` and its index. `kind`
/// names the table in the errors, such as "state table".
fn operator_table_and_index(
    schema: &Schema,
    kind: &str,
    table_name: &str,
    view_name: &str,
) -> Result<(Arc<BTreeTable>, Arc<Index>)> {
    let table = schema
        .get_btree_table(NamespaceId::ROOT, table_name)
        .ok_or_else(|| {
            LimboError::InternalError(format!(
                "{kind} {table_name} of materialized view {view_name} not found"
            ))
        })?;
    let index = schema
        .get_indices(NamespaceId::ROOT, table_name)
        .next()
        .cloned()
        .ok_or_else(|| {
            LimboError::InternalError(format!(
                "{kind} {table_name} of materialized view {view_name} has no index"
            ))
        })?;
    Ok((table, index))
}

impl Connection {
    /// The root pages of the btrees that the maintenance program of `view`
    /// scans from the start, and of the indexes it seeks.
    #[cfg(feature = "test_helper")]
    pub fn materialized_view_maintenance_access(
        self: &Arc<Self>,
        view: &str,
    ) -> Result<(Vec<i64>, Vec<i64>)> {
        use crate::vdbe::insn::{Insn, RegisterOrLiteral};
        let schema = self.schema.read();
        let view_mutex = schema
            .get_materialized_view(crate::namespace::NamespaceId::ROOT, view)
            .expect("the view exists");
        let (select, root_page, num_view_columns) = {
            let view = view_mutex.lock();
            (
                view.select_stmt.clone(),
                view.get_root_page(),
                view.column_schema.flat_columns()?.len(),
            )
        };
        let program = compile_maintenance_program(
            view,
            &select,
            root_page,
            num_view_columns,
            MaintenanceInput::TransactionDelta,
            &schema,
            self,
        )?;
        let mut roots = std::collections::HashMap::new();
        let (mut rewound, mut seeked) = (Vec::new(), Vec::new());
        for insn in &program.prepared.insns {
            match insn {
                Insn::OpenRead {
                    cursor_id,
                    root_page,
                    ..
                }
                | Insn::OpenWrite {
                    cursor_id,
                    root_page: RegisterOrLiteral::Literal(root_page),
                    ..
                } => {
                    roots.insert(*cursor_id, *root_page);
                }
                Insn::Rewind { cursor_id, .. } => rewound.extend(roots.get(cursor_id)),
                Insn::SeekGE {
                    is_index: true,
                    cursor_id,
                    ..
                } => seeked.extend(roots.get(cursor_id)),
                _ => {}
            }
        }
        Ok((rewound, seeked))
    }
}
