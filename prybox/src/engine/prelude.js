// prybox's JavaScript prelude. It runs once per session, before any user code.
//
// Every framework call goes through one bridge, `__prybox_call(name, argsJson)`, which resolves
// to a JSON envelope: `{ ok: true, value }` or `{ ok: false, error: { kind, message } }`. Keeping
// the bridge JSON-only keeps the Rust side small and the JS API easy to extend.
(() => {
  'use strict';

  const bridge = globalThis.__prybox_call;
  const logBridge = globalThis.__prybox_log;
  const features = JSON.parse(globalThis.__prybox_features || '[]');
  delete globalThis.__prybox_features;

  // Text with a lone half of a surrogate pair, as `"😀".slice(0, 1)` makes, as valid Unicode,
  // which JSON readers outside JavaScript require.
  const wellFormed = (text) => (typeof text.toWellFormed === 'function' ? text.toWellFormed() : text);

  // Arguments as JSON. An `undefined` field is left out, as `JSON.stringify` leaves it, so it
  // means "not given" rather than NULL; a missing argument is null.
  const encode = (args) =>
    JSON.stringify(args, (_key, value) => {
      if (typeof value === 'bigint') return value.toString();
      if (typeof value === 'string') return wellFormed(value);
      if (value instanceof Map) return Object.fromEntries(value);
      if (value instanceof Set) return [...value];
      return value;
    });

  const call = async (name, ...args) => {
    const raw = await bridge(name, encode(args));
    const envelope = JSON.parse(raw);
    // The evaluation that made the call has ended: nothing after it may run...
    if (envelope.abandoned) return new Promise(() => {});
    if (envelope.ok) return envelope.value;
    const error = new Error(envelope.error.message);
    error.name = envelope.error.kind || 'Error';
    throw error;
  };

  const define = (name, value) => {
    Object.defineProperty(globalThis, name, { value, writable: true, configurable: true, enumerable: false });
  };

  // ---------------------------------------------------------------------------------------------
  // Output: turn any JS value into a JSON tree the Rust side can print, color, or return.
  // ---------------------------------------------------------------------------------------------

  const TABLE = Symbol('prybox.table');

  // An own data property, so a key such as `__proto__` is kept rather than set the prototype.
  const put = (target, key, value) =>
    Object.defineProperty(target, key, { value, enumerable: true, writable: true, configurable: true });

  const toTree = (value, ancestors, depth) => {
    if (value === null) return null;
    switch (typeof value) {
      case 'undefined':
        return null;
      case 'number':
        return Number.isFinite(value) ? value : String(value);
      case 'bigint':
        return `${value}n`;
      case 'string':
        return wellFormed(value);
      case 'boolean':
        return value;
      case 'symbol':
        return value.toString();
      case 'function':
        if (value instanceof Query) return value.toJSON();
        return `[Function: ${value.name || 'anonymous'}]`;
    }
    if (value instanceof Query) return value.toJSON();
    if (ancestors.includes(value)) return '[Circular]';
    if (depth > 24) return '[Object]';
    if (value instanceof Date) return Number.isNaN(value.getTime()) ? 'Invalid Date' : value.toISOString();
    if (value instanceof Error) {
      return { name: value.name, message: value.message, stack: value.stack };
    }
    if (value instanceof Promise) return '[Promise]';
    if (value instanceof RegExp) return value.toString();
    const nested = [...ancestors, value];
    if (value instanceof Map) {
      const out = {};
      for (const [k, v] of value) put(out, String(k), toTree(v, nested, depth + 1));
      return out;
    }
    if (value instanceof Set) return [...value].map((v) => toTree(v, nested, depth + 1));
    if (Array.isArray(value) || ArrayBuffer.isView(value)) {
      return Array.from(value, (v) => toTree(v, nested, depth + 1));
    }
    if (typeof value.toJSON === 'function') return toTree(value.toJSON(), nested, depth + 1);
    const out = {};
    for (const key of Object.keys(value)) {
      const v = value[key];
      if (v !== undefined) put(out, key, toTree(v, nested, depth + 1));
    }
    return out;
  };

  const serialize = (value) => {
    if (value && value[TABLE]) {
      return JSON.stringify({ $prybox: 'table', rows: toTree(value.rows, [], 0), columns: value.columns || null });
    }
    return JSON.stringify({ $prybox: 'value', value: toTree(value, [], 0) });
  };

  const format = (value) => {
    if (typeof value === 'string') return wellFormed(value);
    const tree = toTree(value, [], 0);
    return typeof tree === 'string' ? tree : JSON.stringify(tree, null, 2);
  };

  // ---------------------------------------------------------------------------------------------
  // console, table(), sleep(), dump()
  // ---------------------------------------------------------------------------------------------

  const log = (level) => (...args) => logBridge(level, args.map(format).join(' '));
  define('console', {
    log: log('log'),
    info: log('info'),
    warn: log('warn'),
    error: log('error'),
    debug: log('debug'),
    table: (rows, columns) => logBridge('table', JSON.stringify({ rows: toTree(tableRows(rows), [], 0), columns: columns || null })),
  });

  // The rows `table()` and `console.table()` show: a list, or one object as one row.
  function tableRows(rows) {
    if (rows instanceof Query) {
      throw new TypeError('table() takes rows: await the query first, as in table(await db.books.limit(10).get())');
    }
    return Array.isArray(rows) ? rows : rows && typeof rows === 'object' ? [rows] : [];
  }

  define('table', (rows, columns) => ({ [TABLE]: true, rows: tableRows(rows), columns }));

  define('dump', (...args) => {
    log('log')(...args);
    return args.length === 1 ? args[0] : args;
  });

  define('sleep', (ms = 0) => {
    const millis = Number(ms);
    if (Number.isNaN(millis)) return Promise.reject(new TypeError('sleep(ms) takes a number of milliseconds'));
    // JSON has no Infinity; a number this large sleeps until the timeout just the same...
    return call('sleep', millis === Infinity ? 1e300 : millis).then(() => undefined);
  });

  // ---------------------------------------------------------------------------------------------
  // Fluent table queries: db.books.where('id', '>', 3).orderBy('title').limit(5).get()
  // ---------------------------------------------------------------------------------------------

  const OPERATORS = ['=', '==', '!=', '<>', '<', '<=', '>', '>=', 'like', 'not like'];

  const describeClause = (w) => {
    switch (w.type) {
      case 'basic':
        return `${w.column} ${w.operator} ${JSON.stringify(w.value)}`;
      case 'null':
        return `${w.column} is null`;
      case 'not_null':
        return `${w.column} is not null`;
      case 'group':
        return `(${describeClauses(w.wheres)})`;
      case 'has':
        return `${w.negate ? 'doesnt have' : 'has'} ${w.relation}${w.wheres.length ? ` (${describeClauses(w.wheres)})` : ''}`;
      case 'scope':
        return w.name;
      case 'raw':
        return w.sql;
      default:
        return `${w.column} ${w.type.replace('_', ' ')} ${JSON.stringify(w.values)}`;
    }
  };

  // A count a query takes, such as `limit(10)`: a whole number, not NaN, which would drop it.
  const wholeNumber = (method, value) => {
    const number = Number(value);
    if (!Number.isSafeInteger(number) || number < 0) throw new TypeError(`${method}(..) takes a whole number, not ${String(value)}`);
    return number;
  };

  const describeClauses = (wheres) =>
    wheres.map((w, i) => (i === 0 ? '' : w.boolean === 'or' ? 'or ' : 'and ') + describeClause(w)).join(' ');

  // An aggregate to select or filter groups by: `db.count("id").as("books")`.
  const aggregateOf = (aggregate) => (column = '*') => ({
    aggregate,
    column: String(column),
    alias: null,
    as(alias) {
      return { aggregate, column: String(column), alias: String(alias) };
    },
  });
  const selection = (item) =>
    item && typeof item === 'object' && (item.aggregate || item.raw) ? { ...item } : String(item);

  class Query {
    constructor(table, spec) {
      Object.defineProperty(this, '_spec', {
        value: spec || { table, wheres: [], select: null, orders: [], limit: null, offset: null },
        enumerable: false,
      });
    }

    _with(change) {
      // Copied as the host will read it, so a BigInt key copies as its digits...
      const spec = JSON.parse(encode(this._spec));
      change(spec);
      return new this.constructor(null, spec);
    }

    // -- constraints -------------------------------------------------------------------------
    // Each `where…` has an `orWhere…` twin. `and` binds tighter than `or`, as in SQL, and
    // `where(q => q.where(..).orWhere(..))` groups clauses in parentheses.

    _clause(boolean, clause) {
      return this._with((s) => s.wheres.push({ ...clause, boolean }));
    }

    _fresh() {
      const spec = JSON.parse(encode(this._spec));
      spec.wheres = [];
      return new this.constructor(null, spec);
    }

    _group(boolean, build) {
      const inner = build(this._fresh());
      if (!(inner instanceof Query)) {
        throw new TypeError('a where(q => ...) callback must return the query it was given, as in q => q.where(..).orWhere(..)');
      }
      // An empty group adds nothing, as in Laravel, so `where({})` leaves the query unconstrained.
      if (!inner._spec.wheres.length) return this;
      return this._clause(boolean, { type: 'group', wheres: inner._spec.wheres });
    }

    _where(boolean, args) {
      let [column, operator, value] = args;
      if (typeof column === 'function') return this._group(boolean, column);
      if (column && typeof column === 'object' && !Array.isArray(column)) {
        return this._group(boolean, (q) => Object.entries(column).reduce((query, [key, v]) => query.where(key, v), q));
      }
      if (args.length === 2) {
        value = operator;
        operator = '=';
      }
      operator = String(operator).toLowerCase();
      if (!OPERATORS.includes(operator)) {
        throw new TypeError(`Unsupported operator \`${operator}\`. Use one of: ${OPERATORS.join(', ')}`);
      }
      // `where("email", user.emial)` is a typo, not a search for NULL...
      if (value === undefined) {
        throw new TypeError(`where("${column}", ..) got undefined; pass null to match NULL`);
      }
      if (value === null) {
        if (operator === '=' || operator === '==') return this._clause(boolean, { type: 'null', column });
        if (operator === '!=' || operator === '<>') return this._clause(boolean, { type: 'not_null', column });
      }
      return this._clause(boolean, { type: 'basic', column, operator, value });
    }

    where(...args) {
      return this._where('and', args);
    }

    orWhere(...args) {
      return this._where('or', args);
    }

    whereNot(column, value) {
      return this.where(column, '!=', value);
    }

    orWhereNot(column, value) {
      return this.orWhere(column, '!=', value);
    }

    whereLike(column, pattern) {
      return this.where(column, 'like', pattern);
    }

    orWhereLike(column, pattern) {
      return this.orWhere(column, 'like', pattern);
    }

    whereIn(column, values) {
      return this._clause('and', { type: 'in', column, values: [...values] });
    }

    orWhereIn(column, values) {
      return this._clause('or', { type: 'in', column, values: [...values] });
    }

    whereNotIn(column, values) {
      return this._clause('and', { type: 'not_in', column, values: [...values] });
    }

    orWhereNotIn(column, values) {
      return this._clause('or', { type: 'not_in', column, values: [...values] });
    }

    whereNull(column) {
      return this._clause('and', { type: 'null', column });
    }

    orWhereNull(column) {
      return this._clause('or', { type: 'null', column });
    }

    whereNotNull(column) {
      return this._clause('and', { type: 'not_null', column });
    }

    orWhereNotNull(column) {
      return this._clause('or', { type: 'not_null', column });
    }

    whereBetween(column, [low, high]) {
      return this._clause('and', { type: 'between', column, values: [low, high] });
    }

    orWhereBetween(column, [low, high]) {
      return this._clause('or', { type: 'between', column, values: [low, high] });
    }

    // -- shaping -----------------------------------------------------------------------------

    // Columns (`"users.name as author"`), aggregates (`db.count("id").as("books")`), or both.
    select(...columns) {
      const list = columns.length === 1 && Array.isArray(columns[0]) ? columns[0] : columns;
      return this._with((s) => (s.select = list.map(selection)));
    }

    addSelect(...columns) {
      const list = columns.length === 1 && Array.isArray(columns[0]) ? columns[0] : columns;
      return this._with((s) => (s.select = [...(s.select || []), ...list.map(selection)]));
    }

    selectRaw(sql) {
      return this._with((s) => (s.select = [...(s.select || []), { raw: String(sql) }]));
    }

    distinct() {
      return this._with((s) => (s.distinct = true));
    }

    // -- joins and groups -----------------------------------------------------------------
    // `join("users", "users.id", "books.user_id")`, or with an operator in the middle. A table
    // may take an alias: `join("users as u", "u.id", "books.user_id")`.

    _join(kind, table, first, operator, second) {
      if (second === undefined) {
        second = operator;
        operator = '=';
      }
      return this._with((s) =>
        (s.joins = [...(s.joins || []), { kind, table: String(table), first, operator: String(operator), second }]),
      );
    }

    join(table, first, operator, second) {
      return this._join('inner', table, first, operator, second);
    }

    leftJoin(table, first, operator, second) {
      return this._join('left', table, first, operator, second);
    }

    rightJoin(table, first, operator, second) {
      return this._join('right', table, first, operator, second);
    }

    crossJoin(table) {
      return this._with((s) => (s.joins = [...(s.joins || []), { kind: 'cross', table: String(table) }]));
    }

    groupBy(...columns) {
      const list = columns.length === 1 && Array.isArray(columns[0]) ? columns[0] : columns;
      return this._with((s) => (s.groups = [...(s.groups || []), ...list.map(String)]));
    }

    // `having("books", ">", 1)` on a selected name, or `having(db.count("id"), ">", 1)`.
    _having(boolean, target, ...rest) {
      let [operator, value] = rest;
      if (rest.length < 2) {
        value = operator;
        operator = '=';
      }
      if (value === undefined) throw new TypeError(`having(${JSON.stringify(String(target.alias || target.column || target))}, ..) got undefined`);
      const clause = target && typeof target === 'object' && target.aggregate
        ? { aggregate: { aggregate: target.aggregate, column: target.column } }
        : { column: String(target) };
      return this._with((s) => (s.havings = [...(s.havings || []), { ...clause, operator: String(operator).toLowerCase(), value, boolean }]));
    }

    having(...args) {
      return this._having('and', ...args);
    }

    orHaving(...args) {
      return this._having('or', ...args);
    }

    havingRaw(sql) {
      return this._with((s) => (s.havings = [...(s.havings || []), { raw: String(sql), boolean: 'and' }]));
    }

    // -- raw SQL --------------------------------------------------------------------------
    // Fragments go into the query as written, without bindings; use db.query(sql, params) for
    // SQL with values. The session's guards check the statement either way.

    whereRaw(sql) {
      return this._clause('and', { type: 'raw', sql: String(sql) });
    }

    orWhereRaw(sql) {
      return this._clause('or', { type: 'raw', sql: String(sql) });
    }

    orderByRaw(sql, direction) {
      const dir = direction === undefined ? '' : String(direction).toLowerCase();
      if (dir !== '' && dir !== 'asc' && dir !== 'desc') throw new TypeError('orderByRaw direction must be `asc` or `desc`');
      return this._with((s) => s.orders.push({ raw: String(sql), direction: dir }));
    }

    orderBy(column, direction = 'asc') {
      const dir = String(direction).toLowerCase();
      if (dir !== 'asc' && dir !== 'desc') throw new TypeError('orderBy direction must be `asc` or `desc`');
      return this._with((s) => s.orders.push({ column, direction: dir }));
    }

    orderByDesc(column) {
      return this.orderBy(column, 'desc');
    }

    latest(column = 'created_at') {
      return this.orderBy(column, 'desc');
    }

    oldest(column = 'created_at') {
      return this.orderBy(column, 'asc');
    }

    limit(count) {
      return this._with((s) => (s.limit = count === null ? null : wholeNumber('limit', count)));
    }

    take(count) {
      return this.limit(count);
    }

    offset(count) {
      return this._with((s) => (s.offset = count === null ? null : wholeNumber('offset', count)));
    }

    skip(count) {
      return this.offset(count);
    }

    // -- reading -----------------------------------------------------------------------------

    get() {
      return call('table.get', this._spec);
    }

    all() {
      return this.get();
    }

    first() {
      return call('table.first', this._spec);
    }

    find(id) {
      return call('table.find', this._spec, id);
    }

    async findOrFail(id) {
      const row = await this.find(id);
      if (row === null) {
        const error = new Error(`No row in \`${this._spec.table}\` has the key ${JSON.stringify(id)}`);
        error.name = 'RecordNotFound';
        throw error;
      }
      return row;
    }

    count() {
      return call('table.count', this._spec);
    }

    exists() {
      return call('table.exists', this._spec);
    }

    async doesntExist() {
      return !(await this.exists());
    }

    pluck(column) {
      return call('table.pluck', this._spec, column);
    }

    async value(column) {
      const values = await this.limit(1).pluck(column);
      return values.length ? values[0] : null;
    }

    sum(column) {
      return call('table.aggregate', this._spec, 'sum', column);
    }

    avg(column) {
      return call('table.aggregate', this._spec, 'avg', column);
    }

    min(column) {
      return call('table.aggregate', this._spec, 'min', column);
    }

    max(column) {
      return call('table.aggregate', this._spec, 'max', column);
    }

    toSql() {
      return call('table.toSql', this._spec);
    }

    // -- writing (blocked in --read-only, rolled back in --dry-run) ---------------------------

    insert(rows) {
      return call('table.insert', this._spec, Array.isArray(rows) ? rows : [rows]);
    }

    create(attributes) {
      return call('table.create', this._spec, attributes);
    }

    update(values) {
      return call('table.update', this._spec, values, false);
    }

    updateAll(values) {
      return call('table.update', this._spec, values, true);
    }

    delete() {
      return call('table.delete', this._spec, false);
    }

    deleteAll() {
      return call('table.delete', this._spec, true);
    }

    increment(column, amount = 1) {
      return call('table.increment', this._spec, column, Number(amount));
    }

    decrement(column, amount = 1) {
      return call('table.increment', this._spec, column, -Number(amount));
    }

    // -- display -----------------------------------------------------------------------------

    // -- pages ------------------------------------------------------------------------------
    // The query builder's own paging: `chunk` takes pages by limit and offset (so it needs an
    // orderBy), and `chunkById` after the last key, which stays correct when the loop body updates
    // or deletes rows. A callback returning `false` stops early.

    async _pages(paging, size, visit) {
      const id = await call('query.open', this._spec, paging, Number(size));
      try {
        for (let page = 0; ; page++) {
          const rows = await call('query.next', id);
          if (rows === null) return true;
          if ((await visit(rows.map((row) => this._item(row)), page)) === false) return false;
        }
      } finally {
        await call('query.close', id);
      }
    }

    async *_stream(paging, size) {
      const id = await call('query.open', this._spec, paging, Number(size));
      try {
        for (;;) {
          const rows = await call('query.next', id);
          if (rows === null) return;
          for (const row of rows) yield this._item(row);
        }
      } finally {
        await call('query.close', id);
      }
    }

    _item(row) {
      return row;
    }

    chunk(size, callback) {
      return this._pages('offset', size, callback);
    }

    chunkById(size, callback) {
      return this._pages('id', size, callback);
    }

    chunkByIdDesc(size, callback) {
      return this._pages('id_desc', size, callback);
    }

    // `for await (const row of db.books.where(..).lazyById())`: one row at a time, in pages of `size`.
    lazy(size = 1000) {
      return this._stream('offset', size);
    }

    lazyById(size = 1000) {
      return this._stream('id', size);
    }

    lazyByIdDesc(size = 1000) {
      return this._stream('id_desc', size);
    }

    toString() {
      return this.toJSON();
    }

    toJSON() {
      const s = this._spec;
      const parts = [`[Query ${s.table}`];
      if (s.wheres.length) parts.push(`where ${describeClauses(s.wheres)}`);
      if ((s.scopes || []).length) parts.push(`scoped ${s.scopes.join(', ')}`);
      for (const join of s.joins || []) parts.push(`${join.kind} join ${join.table}`);
      if ((s.groups || []).length) parts.push(`group by ${s.groups.join(', ')}`);
      if (s.orders.length) parts.push(`order by ${s.orders.map((o) => (o.raw ? `${o.raw}${o.direction ? ` ${o.direction}` : ''}` : `${o.column} ${o.direction}`)).join(', ')}`);
      if (s.limit !== null) parts.push(`limit ${s.limit}`);
      if (s.offset !== null) parts.push(`offset ${s.offset}`);
      return `${parts.join(' ')}] (await .get(), .first(), .count(), ...)`;
    }
  }

  // ---------------------------------------------------------------------------------------------
  // Models: User.where("email", e).with("books").first(), User.create({...}), user.update({...})
  // Writes go through the application's model, so its hooks and events run and secrets are hashed.
  // ---------------------------------------------------------------------------------------------

  const keyLookup = (meta, key) => ({
    model: meta.model,
    table: meta.table,
    key: meta.key,
    wheres: [{ type: 'basic', column: meta.key, operator: '=', value: key }],
    select: null,
    orders: [],
    limit: null,
    offset: null,
    with: [],
  });

  // A model the script got back. Its methods live on the prototype, so printing it shows only
  // the model's own fields.
  class ModelRecord {
    async update(values) {
      const meta = this.__model;
      const [fresh] = await call('model.update', keyLookup(meta, this[meta.recordKey]), values, false);
      if (fresh) Object.assign(this, fresh);
      return this;
    }

    async delete() {
      const meta = this.__model;
      return (await call('model.delete', keyLookup(meta, this[meta.recordKey]), false)) > 0;
    }

    async refresh() {
      const meta = this.__model;
      const [fresh] = await call('model.get', keyLookup(meta, this[meta.recordKey]));
      if (fresh) Object.assign(this, fresh);
      return this;
    }

    async load(...relations) {
      const meta = this.__model;
      const spec = keyLookup(meta, this[meta.recordKey]);
      spec.with = relations.flat();
      const [fresh] = await call('model.get', spec);
      if (fresh) Object.assign(this, fresh);
      return this;
    }
  }

  // The model's own methods: `user.fullName()` on a record, `User.byEmail(..)` on the model. A
  // method taking `&mut self` hands back the record as it left it.
  const modelMethod = (spec, name, keyOf) =>
    async (...args) => {
      const target = keyOf();
      const out = await call('model.call', { model: spec.model, table: spec.table }, target ? target[spec.recordKey] : null, name, args);
      if (target && out.record) Object.assign(target, out.record);
      return fromHost(out.value);
    };

  // Each model's spec by name, so a function that returns models hands back records...
  const modelSpecs = {};

  // A function's result: a model, or a list of them, arrives tagged, and becomes records.
  const fromHost = (value) => {
    if (!value || typeof value !== 'object' || (value.$prybox !== 'record' && value.$prybox !== 'records')) return value;
    const spec = Object.prototype.hasOwnProperty.call(modelSpecs, value.model) ? modelSpecs[value.model] : null;
    if (value.$prybox === 'record') return spec ? record(spec, value.value) : value.value;
    return spec ? value.value.map((row) => record(spec, row)) : value.value;
  };

  const record = (spec, row) => {
    if (row === null || row === undefined) return null;
    const instance = Object.create(ModelRecord.prototype);
    Object.defineProperty(instance, '__model', {
      value: { model: spec.model, table: spec.table, key: spec.key, recordKey: spec.recordKey || spec.key },
      enumerable: false,
    });
    Object.assign(instance, row);
    for (const method of spec.methods || []) {
      if (method.onRecord && !(method.name in instance)) {
        Object.defineProperty(instance, method.name, { value: modelMethod(spec, method.name, () => instance), enumerable: false });
      }
    }
    return instance;
  };

  // `User.factory().unverified().count(10).create({ name: "Ann" })`: creates through the model's
  // `#[factory]`, so its definition, states, hooks, and events all run.
  class ModelFactory {
    constructor(spec, plan) {
      Object.defineProperty(this, '_spec', { value: spec, enumerable: false });
      Object.defineProperty(this, '_plan', { value: plan || { states: [], count: null }, enumerable: false });
      for (const state of spec.factoryStates || []) {
        if (!(state in this)) {
          Object.defineProperty(this, state, { value: () => this.state(state), enumerable: false });
        }
      }
    }

    state(name) {
      return new ModelFactory(this._spec, { ...this._plan, states: [...this._plan.states, String(name)] });
    }

    count(count) {
      return new ModelFactory(this._spec, { ...this._plan, count: Math.max(0, Number(count) || 0) });
    }

    async create(values = {}) {
      const plan = { count: this._plan.count, states: this._plan.states, values };
      const rows = await call('model.factory', this._spec, plan);
      const records = rows.map((row) => record(this._spec, row));
      return this._plan.count === null ? records[0] : records;
    }

    toJSON() {
      const states = this._plan.states.map((state) => `.${state}()`).join('');
      const count = this._plan.count === null ? '' : `.count(${this._plan.count})`;
      return `[Factory ${this._spec.model}.factory()${states}${count}] (await .create({...overrides}))`;
    }
  }

  class ModelQuery extends Query {
    constructor(table, spec) {
      super(table, spec);
      // Each scope is a method too, such as `Post.popular()`, unless the name is taken...
      for (const scope of [...(this._spec.conditionScopes || []), ...(this._spec.builderScopes || [])]) {
        if (!(scope in this)) {
          Object.defineProperty(this, scope, { value: () => this.scope(scope), enumerable: false });
        }
      }
      // ...and so is each associated function the model exposes, such as `User.byEmail(..)`.
      for (const method of this._spec.methods || []) {
        if (!method.onRecord && !(method.name in this)) {
          Object.defineProperty(this, method.name, { value: modelMethod(this._spec, method.name, () => null), enumerable: false });
        }
      }
    }

    // A condition scope filters like a where, so it can join with `or` and sit in a group; a
    // builder scope (one that takes the query, and may order or limit it) applies to the whole query.
    scope(name) {
      name = String(name);
      if ((this._spec.builderScopes || []).includes(name)) {
        return this._with((s) => (s.scopes = [...(s.scopes || []), name]));
      }
      return this._clause('and', { type: 'scope', name });
    }

    orScope(name) {
      return this._clause('or', { type: 'scope', name: String(name) });
    }

    _has(boolean, relation, build, negate) {
      let wheres = [];
      if (typeof build === 'function') {
        // The related model's query, so its scopes work inside: `q => q.popular()`.
        const related = globalThis[(this._spec.related || {})[relation]];
        const start = related instanceof ModelQuery
          ? related
          : new ModelQuery(null, { model: null, table: null, key: 'id', wheres: [], select: null, orders: [], limit: null, offset: null, with: [], scopes: [] });
        const inner = build(start);
        if (!(inner instanceof Query)) {
          throw new TypeError('a whereHas(relation, q => ...) callback must return the query it was given');
        }
        if ((inner._spec.scopes || []).length) {
          throw new TypeError(`\`${inner._spec.scopes[0]}\` reshapes a query, so it can't filter inside whereHas`);
        }
        wheres = inner._spec.wheres;
      }
      return this._clause(boolean, { type: 'has', relation: String(relation), wheres, negate });
    }

    whereHas(relation, build) {
      return this._has('and', relation, build, false);
    }

    orWhereHas(relation, build) {
      return this._has('or', relation, build, false);
    }

    whereDoesntHave(relation, build) {
      return this._has('and', relation, build, true);
    }

    orWhereDoesntHave(relation, build) {
      return this._has('or', relation, build, true);
    }

    has(relation) {
      return this.whereHas(relation);
    }

    doesntHave(relation) {
      return this.whereDoesntHave(relation);
    }

    factory() {
      if (!this._spec.hasFactory) {
        throw new TypeError(`${this._spec.model} has no factory. Define one with #[factory(${this._spec.model})] next to the model`);
      }
      return new ModelFactory(this._spec);
    }

    with(...relations) {
      const list = relations.flat().map(String);
      return this._with((s) => s.with.push(...list));
    }

    select() {
      throw new TypeError(
        `${this._spec.model} queries return whole models; use .pluck(column), or the ${this._spec.table} table's proxy`,
      );
    }

    // `User.withCount("books")`: each user gets `books_count`, through the model's `with_count`.
    withCount(...relations) {
      const list = relations.flat().map(String);
      return this._with((s) => (s.withCount = [...(s.withCount || []), ...list]));
    }

    async get() {
      return (await call('model.get', this._spec)).map((row) => record(this._spec, row));
    }

    _item(row) {
      return record(this._spec, row);
    }

    _rows(method) {
      throw new TypeError(
        `${this._spec.model} queries return whole models, so they can't ${method}; use the ${this._spec.table} table's proxy, or whereHas`,
      );
    }

    addSelect() {
      return this._rows('select columns');
    }

    selectRaw() {
      return this._rows('select columns');
    }

    distinct() {
      return this._rows('be distinct');
    }

    _join() {
      return this._rows('join');
    }

    crossJoin() {
      return this._rows('join');
    }

    groupBy() {
      return this._rows('group');
    }

    _having() {
      return this._rows('group');
    }

    havingRaw() {
      return this._rows('group');
    }

    async first() {
      const rows = await this.limit(1).get();
      return rows.length ? rows[0] : null;
    }

    find(key) {
      return this.where(this._spec.key, key).first();
    }

    count() {
      return call('model.count', this._spec);
    }

    exists() {
      return call('model.exists', this._spec);
    }

    pluck(column) {
      if ((this._spec.secret || []).includes(column)) {
        throw new TypeError(`\`${this._spec.model}.${column}\` is secret, so the model won't show it`);
      }
      return call('model.pluck', this._spec, column);
    }

    async create(attributes) {
      return record(this._spec, await call('model.create', this._spec, attributes));
    }

    async insert(rows) {
      const list = Array.isArray(rows) ? rows : [rows];
      for (const row of list) await this.create(row);
      return list.length;
    }

    async update(values) {
      return (await call('model.update', this._spec, values, false)).length;
    }

    async updateAll(values) {
      return (await call('model.update', this._spec, values, true)).length;
    }

    delete() {
      return call('model.delete', this._spec, false);
    }

    deleteAll() {
      return call('model.delete', this._spec, true);
    }

    increment() {
      throw new TypeError('use .update({ column: value }) on a model, or the raw table\'s .increment(..), as in db.books.where(..).increment(..)');
    }

    decrement() {
      return this.increment();
    }

    toJSON() {
      const text = super.toJSON().replace(`[Query ${this._spec.table}`, `[Model ${this._spec.model}`);
      if (!this._spec.with.length) return text;
      // Before the description's own closing bracket, not a `whereIn` list's...
      const end = text.lastIndexOf('] (await');
      return `${text.slice(0, end)} with ${this._spec.with.join(', ')}${text.slice(end)}`;
    }
  }

  // ---------------------------------------------------------------------------------------------
  // Framework globals
  // ---------------------------------------------------------------------------------------------

  if (features.includes('database')) {
    // One connection's API; `db` is the default connection's, and `db.connection(name)` another's.
    const connectionFor = (connection) => {
      const api = {
        query: (sql, params = []) => call('db.query', connection, sql, params),
        select: (sql, params = []) => call('db.query', connection, sql, params),
        first: (sql, params = []) => call('db.first', connection, sql, params),
        scalar: (sql, params = []) => call('db.scalar', connection, sql, params),
        execute: (sql, params = []) => call('db.execute', connection, sql, params),
        table: (name) =>
          new Query(null, { table: String(name), connection, wheres: [], select: null, orders: [], limit: null, offset: null }),
        tables: () => call('db.tables', connection),
        columns: (name) => call('db.columns', connection, name),
        driver: () => call('db.driver', connection),
        async transaction(callback) {
          await call('db.begin', connection);
          let result;
          try {
            // The callback gets what `transaction` was called on, with its tables...
            result = await callback(this || api);
          } catch (error) {
            await call('db.rollback', connection);
            throw error;
          }
          await call('db.commit', connection);
          return result;
        },
      };
      return api;
    };
    // `db.connection("reporting").events` is that connection's `events` table...
    const withTables = (api) =>
      new Proxy(api, {
        get(target, property, receiver) {
          if (typeof property !== 'string' || property in target || property === 'then' || property === 'toJSON' || property.startsWith('_')) {
            return Reflect.get(target, property, receiver);
          }
          return target.table(property);
        },
      });
    const db = {
      ...connectionFor(null),
      count: aggregateOf('count'),
      countDistinct: aggregateOf('count_distinct'),
      sum: aggregateOf('sum'),
      avg: aggregateOf('avg'),
      min: aggregateOf('min'),
      max: aggregateOf('max'),
      connection: (name) => withTables(connectionFor(String(name))),
      connections: () => call('db.connections', null),
    };
    define('db', db);
  }

  const cacheFor = (store) => ({
    get: (key, fallback = null) => call('cache.get', store, key).then((v) => (v === null ? fallback : v)),
    put: (key, value, ttlSeconds = 3600) => call('cache.put', store, key, value, ttlSeconds),
    forget: (key) => call('cache.forget', store, key),
    has: (key) => call('cache.has', store, key),
  });
  define('cache', { ...cacheFor(null), store: (name) => cacheFor(String(name)) });

  define('config', (key) => call('config', key === undefined ? null : String(key)));
  define('routes', () => call('routes'));
  define('artisan', (command) => call('artisan', Array.isArray(command) ? command.map(String) : String(command)));

  define('crypt', {
    encrypt: (value) => call('crypt.encrypt', value),
    decrypt: (payload) => call('crypt.decrypt', String(payload)),
    encryptString: (value) => call('crypt.encryptString', String(value)),
    decryptString: (payload) => call('crypt.decryptString', String(payload)),
  });

  define('hash', {
    make: (password) => call('hash.make', String(password)),
    check: (password, hashed) => call('hash.check', String(password), String(hashed)),
    needsRehash: (hashed) => call('hash.needsRehash', String(hashed)),
  });

  const diskFor = (disk) => ({
    get: (path) => call('storage.get', disk, String(path)),
    put: (path, contents) => call('storage.put', disk, String(path), typeof contents === 'string' ? contents : JSON.stringify(contents)),
    exists: (path) => call('storage.exists', disk, String(path)),
    delete: (path) => call('storage.delete', disk, String(path)),
    files: (directory = '') => call('storage.files', disk, String(directory)),
  });
  define('storage', { ...diskFor(null), disk: (name) => diskFor(String(name)) });

  define('http', {
    get: (url, options = {}) => call('http.request', 'GET', String(url), null, options.headers || {}),
    post: (url, body = null, options = {}) => call('http.request', 'POST', String(url), body, options.headers || {}),
    put: (url, body = null, options = {}) => call('http.request', 'PUT', String(url), body, options.headers || {}),
    patch: (url, body = null, options = {}) => call('http.request', 'PATCH', String(url), body, options.headers || {}),
    delete: (url, options = {}) => call('http.request', 'DELETE', String(url), null, options.headers || {}),
  });

  // `await app.get("/api/books", { as: user })`: the app's own routes, in-process, through its
  // middleware and handlers. `as` takes a record, or the key of the app's one user model.
  const appRequest = (method, uri, options = {}) => {
    let user = null;
    const as = options.as;
    if (as !== undefined && as !== null) {
      if (as instanceof ModelRecord) user = { model: as.__model.model, key: as[as.__model.recordKey] };
      else user = { model: null, key: as };
    }
    const sent = {
      json: options.json,
      form: options.form,
      body: options.body === undefined ? undefined : String(options.body),
      headers: options.headers || {},
      cookies: options.cookies || {},
      follow: Boolean(options.followRedirects),
      user,
    };
    return call('app.request', String(method), String(uri), sent);
  };
  define('app', {
    request: appRequest,
    get: (uri, options) => appRequest('GET', uri, options),
    post: (uri, json, options = {}) => appRequest('POST', uri, json === undefined ? options : { json, ...options }),
    put: (uri, json, options = {}) => appRequest('PUT', uri, json === undefined ? options : { json, ...options }),
    patch: (uri, json, options = {}) => appRequest('PATCH', uri, json === undefined ? options : { json, ...options }),
    delete: (uri, options) => appRequest('DELETE', uri, options),
  });

  // A payload's records become their keys, so `{ book: dune }` reaches a model field as `dune.id`,
  // the way the queue stores it.
  const keyed = (payload) => {
    const keyOf = (value) =>
      value instanceof ModelRecord ? value[value.__model.recordKey] : Array.isArray(value) ? value.map(keyOf) : value;
    if (payload === null || typeof payload !== 'object' || Array.isArray(payload)) return payload;
    return Object.fromEntries(Object.entries(payload).map(([field, value]) => [field, keyOf(value)]));
  };

  // Events and notifications that `prybox::discover!()` found, by name. Fields that are models
  // take a key or a record.
  define('events', {
    dispatch: (name, payload = {}) => call('event.dispatch', String(name), keyed(payload)),
    list: () => call('event.list'),
  });
  const recipients = (to) =>
    (Array.isArray(to) ? to : [to]).map((one) =>
      one instanceof ModelRecord ? { model: one.__model.model, key: one[one.__model.recordKey] } : { model: null, key: one },
    );
  const notify = (to, name, data = {}, options = {}) =>
    call('notification.send', String(name), recipients(to), keyed(data), Boolean(options.queue));
  define('notify', notify);
  define('notifications', { send: notify, list: () => call('notification.list') });
  ModelRecord.prototype.notify = function (name, data, options) {
    return notify(this, name, data, options);
  };

  define('queue', {
    dispatch: (job, payload = {}, options = {}) => call('queue.dispatch', String(job), keyed(payload), options),
    dispatchSync: (job, payload = {}) => call('queue.dispatchSync', String(job), keyed(payload)),
    jobs: () => call('queue.jobs'),
  });

  if (features.includes('redis')) {
    // An object or array stores as JSON, not as `[object Object]`...
    const redisText = (value) => (value !== null && typeof value === 'object' ? JSON.stringify(value) : String(value));
    define('redis', {
      command: (name, ...args) => call('redis.command', String(name), args.map(String)),
      get: (key) => call('redis.command', 'GET', [String(key)]),
      set: (key, value, ttlSeconds) =>
        call('redis.command', 'SET', ttlSeconds ? [String(key), redisText(value), 'EX', String(ttlSeconds)] : [String(key), redisText(value)]),
      del: (...keys) => call('redis.command', 'DEL', keys.map(String)),
      exists: (key) => call('redis.command', 'EXISTS', [String(key)]).then((n) => n > 0),
    });
  }

  const fns = {};
  define('fns', fns);

  // What this app offers scripts, for people and agents alike (the REPL's /models and /fns).
  define('prybox', {
    // Everything this app offers scripts, in one call: models, functions, jobs, events, ...
    describe: () => call('meta.describe'),
    models: () => call('meta.models'),
    functions: () => call('meta.functions'),
    tables: () => (features.includes('database') ? call('db.tables', null) : Promise.resolve([])),
    mode: () => call('meta.mode'),
  });

  // ---------------------------------------------------------------------------------------------
  // `_` and `_e`: the last result and the last error, as in PsySH and Node's REPL. Assigning to
  // either yourself turns it into an ordinary variable.
  // ---------------------------------------------------------------------------------------------

  let lastResult;
  let lastError;
  const magic = (name, read) =>
    Object.defineProperty(globalThis, name, {
      configurable: true,
      enumerable: false,
      get: read,
      set(value) {
        Object.defineProperty(globalThis, name, { value, writable: true, configurable: true, enumerable: true });
      },
    });
  magic('_', () => lastResult);
  magic('_e', () => lastError);

  // timeit(fn, runs = 1): how long an (async) function takes.
  define('timeit', async (fn, runs = 1) => {
    if (typeof fn !== 'function') {
      throw new TypeError('timeit takes a function, as in timeit(() => db.books.count(), 10)');
    }
    const times = [];
    let result;
    for (let run = 0; run < Math.max(1, Number(runs) || 1); run++) {
      const started = await call('clock');
      result = await fn();
      times.push((await call('clock')) - started);
    }
    const round = (ms) => Math.round(ms * 1000) / 1000;
    const total = times.reduce((sum, ms) => sum + ms, 0);
    return {
      runs: times.length,
      avgMs: round(total / times.length),
      minMs: round(Math.min(...times)),
      maxMs: round(Math.max(...times)),
      totalMs: round(total),
      result,
    };
  });

  // ---------------------------------------------------------------------------------------------
  // Internals the Rust side calls.
  // ---------------------------------------------------------------------------------------------

  const isIdentifier = (name) => /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(name);

  // Every global prybox itself defines, so `/vars` can list only the script's own.
  const builtins = new Set(Object.getOwnPropertyNames(globalThis));

  const describe = (value) => {
    if (value === null) return 'null';
    if (value instanceof Query) return 'query';
    if (value instanceof ModelRecord) return value.__model.model;
    if (Array.isArray(value) && value.length && value[0] instanceof ModelRecord) return `array(${value.length}) of ${value[0].__model.model}`;
    if (Array.isArray(value)) return `array(${value.length})`;
    if (typeof value === 'function') return value.toString().startsWith('class') ? 'class' : 'function';
    if (typeof value === 'object') return value.constructor && value.constructor.name !== 'Object' ? value.constructor.name : 'object';
    return typeof value;
  };

  define('__prybox', {
    serialize,
    remember(value) {
      lastResult = value;
    },
    rememberError(error) {
      lastError = error;
    },
    // The variables the script defined, with their types and a one-line preview.
    userVariables() {
      const variables = [];
      for (const name of Object.getOwnPropertyNames(globalThis)) {
        if (builtins.has(name) || name.startsWith('__')) continue;
        let value;
        try {
          value = globalThis[name];
        } catch (_) {
          continue;
        }
        let preview = format(value).replace(/\s+/g, ' ');
        if (preview.length > 70) preview = preview.slice(0, 67) + '...';
        variables.push({ name, type: describe(value), value: preview });
      }
      return JSON.stringify(variables);
    },
    // The last error in full, with every stack frame, for `/wtf`.
    lastError() {
      const error = lastError;
      if (error === undefined) return null;
      if (!(error instanceof Error)) return JSON.stringify({ name: 'Uncaught', message: format(error), stack: '' });
      const stack = String(error.stack || '').replace(/<prybox>/g, '<input>').replace(/<prybox:prelude>/g, '<prybox>');
      return JSON.stringify({ name: error.name, message: error.message, stack });
    },
    // A query per table on `db`, such as `db.books`, unless `db` already has the name (as
    // `db.query` does): those stay reachable through `db.table("query")`. Models are the only
    // capitalized globals, so `User` and `db.users` can't be mistaken for each other.
    installTables(json) {
      const db = globalThis.db;
      if (!db) return '[]';
      const installed = [];
      for (const table of JSON.parse(json)) {
        const existing = db[table];
        if (existing instanceof Query && existing._spec.table === table && existing._spec.wheres.length === 0) {
          installed.push([table, table]);
          continue;
        }
        if (table in db) continue;
        Object.defineProperty(db, table, { value: new Query(table), enumerable: true, configurable: true, writable: true });
        installed.push([table, table]);
      }
      return JSON.stringify(installed.map(([name, table]) => [isIdentifier(name) ? `db.${name}` : `db[${JSON.stringify(name)}]`, table]));
    },
    // Define a global per registered model, such as `User`, unless the name is taken.
    installModels(json) {
      for (const model of JSON.parse(json)) {
        const spec = {
          model: model.name,
          table: model.table,
          key: model.key,
          recordKey: model.recordKey || model.key,
          secret: model.secretColumns,
          relations: model.relations,
          hasFactory: model.hasFactory,
          factoryStates: model.factoryStates,
          conditionScopes: model.conditionScopes,
          builderScopes: model.builderScopes,
          related: model.related,
          methods: model.methods,
          scopes: [],
          wheres: [],
          select: null,
          orders: [],
          limit: null,
          offset: null,
          with: [],
        };
        modelSpecs[model.name] = spec;
        if (!isIdentifier(model.name)) continue;
        if (globalThis[model.name] instanceof ModelQuery) continue;
        if (model.name in globalThis) continue;
        define(model.name, new ModelQuery(null, spec));
        builtins.add(model.name);
      }
    },
    // Expose each script function as `fns.name(..)`, and as a global when the name is free. A
    // service's methods (`Billing.refund`) gather on one object per service: `Billing.refund(42)`.
    installFunctions(json) {
      for (const name of JSON.parse(json)) {
        const fn = async (...args) => fromHost(await call('fn', name, args));
        const dot = name.indexOf('.');
        if (dot < 0) {
          fns[name] = fn;
          if (isIdentifier(name) && !(name in globalThis)) {
            define(name, fn);
            builtins.add(name);
          }
          continue;
        }
        const owner = name.slice(0, dot);
        const method = name.slice(dot + 1);
        if (!Object.prototype.hasOwnProperty.call(fns, owner)) fns[owner] = {};
        fns[owner][method] = fn;
        if (isIdentifier(owner) && !(owner in globalThis)) {
          define(owner, fns[owner]);
          builtins.add(owner);
        }
      }
    },
    // Names and members for tab completion: every global and the keys of global objects.
    completionIndex() {
      // What a model query refuses, since it returns whole models...
      const ROWS_ONLY = ['select', 'addSelect', 'selectRaw', 'distinct', 'join', 'leftJoin', 'rightJoin', 'crossJoin', 'groupBy', 'having', 'orHaving', 'havingRaw', 'increment', 'decrement'];
      const index = {};
      for (const name of Object.getOwnPropertyNames(globalThis)) {
        if (name.startsWith('__')) continue;
        let members = [];
        try {
          const value = globalThis[name];
          if (value instanceof Query) {
            const own = value instanceof ModelQuery
              ? [...Object.getOwnPropertyNames(ModelQuery.prototype), ...Object.getOwnPropertyNames(value).filter((m) => m !== '_spec')]
              : [];
            members = [...new Set([...own, ...Object.getOwnPropertyNames(Query.prototype)])].filter(
              (m) => m !== 'constructor' && !m.startsWith('_') && !(value instanceof ModelQuery && ROWS_ONLY.includes(m)),
            );
          } else if (value && (typeof value === 'object' || typeof value === 'function')) {
            members = Object.keys(value).slice(0, 200);
          }
        } catch (_) {
          // A getter threw: offer the name alone.
        }
        index[name] = members;
      }
      // The methods of a table's query, for completion after `db.books.`...
      index['@query'] = Object.getOwnPropertyNames(Query.prototype).filter((m) => m !== 'constructor' && !m.startsWith('_'));
      return JSON.stringify(index);
    },
  });
})();
