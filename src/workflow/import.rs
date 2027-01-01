//! Workflows saved from the ComfyUI editor (the UI format: `nodes`, `links`, `groups`,
//! `definitions.subgraphs`) turned into the API format that `POST /prompt` takes and that the rest
//! of this module reads (`{"<id>": {"class_type", "inputs", "_meta": {"title"}}}`), the way the
//! editor itself builds a prompt from the canvas:
//!
//! - A node's settings (its widgets) become `inputs` by name. Which inputs of a class are widgets,
//!   and in which order, comes from the server's `/object_info`: `INT`, `FLOAT`, `STRING`,
//!   `BOOLEAN`, `COMBO`, a list (the old way to write a combo), a dynamic combo
//!   (`COMFY_DYNAMICCOMBO_V3`, whose chosen option brings sub-settings written `format.codec`) and
//!   any input whose options carry a `widgetType`; `forceInput` makes a socket out of a widget.
//!   Everything else (`MODEL`, `IMAGE`, `*`, `IMAGE,MASK`, `COMFY_MATCHTYPE_V3`,
//!   `COMFY_AUTOGROW_V3`…) is a socket. Editors since 1.5x save the values by name
//!   (`widgets_values_named`), which is read first; older files are read by position
//!   (`widgets_values`), where a seed's `control_after_generate` mode and a loader's upload button
//!   each take one extra entry. Neither of those two reaches the prompt, as in the editor.
//! - A link sets the target's input to `["<origin id>", slot]`. Reroutes pass through, a legacy
//!   PrimitiveNode writes its value into what it feeds, notes and groups go. A muted node (mode 2)
//!   goes with its links; a bypassed node (mode 4) goes and each of its outputs is served by its
//!   input of the same type (same index first, else the first one), as the editor does.
//! - A subgraph instance is flattened: its inner nodes are emitted as `<instance id>:<inner id>`
//!   (nested instances chain the ids). The subgraph's inputs resolve to what feeds the instance
//!   outside, or to the instance's own value for a setting promoted from inside; its outputs to
//!   the inner nodes that serve them.

use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Node types that exist on the canvas only: never sent to the server.
const VIRTUAL: [&str; 4] = ["Reroute", "PrimitiveNode", "Note", "MarkdownNote"];
/// The input and output nodes of a subgraph definition, as its links name them.
const SUBGRAPH_INPUT: &str = "-10";
const SUBGRAPH_OUTPUT: &str = "-20";
/// Types a subgraph's own input can have and still be a setting on the instance.
const WIDGET_TYPES: [&str; 5] = ["INT", "FLOAT", "STRING", "BOOLEAN", "COMBO"];
/// How far a chain of reroutes, bypassed nodes and subgraph boundaries is followed.
const MAX_DEPTH: usize = 512;

/// A ComfyUI graph as the editor saves it (nodes and links, maybe subgraphs).
pub fn is_ui_format(v: &Value) -> bool {
    v.get("nodes").is_some_and(Value::is_array) && v.get("links").is_some_and(Value::is_array)
}

/// A graph in the API format (an object of nodes, each with a class_type).
pub fn is_api_format(v: &Value) -> bool {
    match v.as_object() {
        Some(o) => !o.is_empty() && o.values().all(|n| n.get("class_type").is_some_and(Value::is_string)),
        None => false,
    }
}

/// The UI-format graph `ui` as the API format, the way the ComfyUI front end turns a graph
/// into a prompt. `object_info` is the server's `/object_info` (which inputs of each class are
/// widgets, in which order). Errors say what could not be converted, in plain words.
pub fn ui_to_api(ui: &Value, object_info: &Value) -> Result<Value, String> {
    if !is_ui_format(ui) {
        return Err("This is not a workflow saved from the ComfyUI editor (it has no nodes and links)".into());
    }
    let info = object_info
        .as_object()
        .filter(|o| !o.is_empty())
        .ok_or("the ComfyUI server's node list (/object_info) is unreadable")?;
    let mut c = Converter {
        info,
        defs: HashMap::new(),
        scopes: Vec::new(),
    };
    for d in ui["definitions"]["subgraphs"].as_array().into_iter().flatten() {
        if let Some(id) = d["id"].as_str() {
            c.defs.insert(id.to_string(), d);
        }
    }
    c.build(String::new(), ui, None, None, &mut Vec::new())?;
    c.emit()
}

/// A node or link id as text: the editor writes numbers (some files strings), the API wants text.
fn id_text(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => match n.as_i64() {
            Some(i) => Some(i.to_string()),
            None => n.as_f64().filter(|f| f.fract() == 0.0).map(|f| (f as i64).to_string()),
        },
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn mode(n: &Value) -> i64 {
    n["mode"].as_i64().unwrap_or(0)
}

/// A link of the editor's graph: `[id, from, from_slot, to, to_slot, type]` at the top level, an
/// object `{id, origin_id, origin_slot, target_id, target_slot, type}` inside a subgraph.
#[derive(Clone, Debug)]
struct Link {
    from: String,
    from_slot: usize,
    to: String,
    to_slot: usize,
}

fn parse_link(l: &Value) -> Option<(String, Link)> {
    let (id, from, from_slot, to, to_slot) = match l.as_array() {
        Some(a) => (a.first()?, a.get(1)?, a.get(2)?, a.get(3)?, a.get(4)?),
        None => (&l["id"], &l["origin_id"], &l["origin_slot"], &l["target_id"], &l["target_slot"]),
    };
    let link = Link {
        from: id_text(from)?,
        from_slot: from_slot.as_u64()? as usize,
        to: id_text(to)?,
        to_slot: to_slot.as_u64()? as usize,
    };
    Some((id_text(id)?, link))
}

/// Can an output of type `a` serve an input of type `b`? Equal types, a wildcard, or a type among
/// a comma-joined list of accepted ones.
fn same_type(a: &str, b: &str) -> bool {
    let (a, b): (Vec<&str>, Vec<&str>) = (a.split(',').map(str::trim).collect(), b.split(',').map(str::trim).collect());
    a.contains(&"*") || b.contains(&"*") || a.iter().any(|x| b.contains(x))
}

/// What a node's input receives once the canvas-only nodes are resolved.
enum Source {
    /// Another node's output.
    Link(String, usize),
    /// A plain value (a PrimitiveNode's, or an instance's setting written into the subgraph).
    Value(Value),
    /// Nothing: the origin was muted, or the chain ends without a node.
    None,
}

/// What an `/object_info` input is on the canvas.
#[derive(Debug, PartialEq)]
enum Kind {
    /// One widget, one value: INT, FLOAT, STRING, BOOLEAN, COMBO, or a custom `widgetType`.
    Plain,
    /// A combo written as a list of choices (the old way).
    Combo,
    /// A combo whose chosen option brings sub-settings (`COMFY_DYNAMICCOMBO_V3`).
    Dynamic,
    /// Rows of settings added on the canvas (`COMFY_DYNAMICGROUP_V3`), or inputs added on the
    /// canvas (`COMFY_AUTOGROW_V3`, sockets, with a widget when the template says so).
    Rows,
}

/// A widget of some kind, or a socket (None).
fn widget_kind(spec: &Value) -> Option<Kind> {
    let arr = spec.as_array()?;
    let first = arr.first()?;
    let opts = arr.get(1).and_then(Value::as_object);
    if opts.is_some_and(|o| o.get("forceInput").and_then(Value::as_bool) == Some(true)) {
        return None;
    }
    if first.is_array() {
        return Some(Kind::Combo);
    }
    let t = first.as_str()?;
    if opts.is_some_and(|o| o.get("widgetType").is_some_and(Value::is_string)) {
        return Some(Kind::Plain);
    }
    match t {
        "INT" | "FLOAT" | "STRING" | "BOOLEAN" | "COMBO" => Some(Kind::Plain),
        "COMFY_DYNAMICCOMBO_V3" => Some(Kind::Dynamic),
        "COMFY_DYNAMICGROUP_V3" | "COMFY_AUTOGROW_V3" => Some(Kind::Rows),
        _ => None,
    }
}

/// The value a widget takes when the file carries none for it (a class that gained a setting
/// since the file was saved): the spec's default, as the editor does. Null when there is none.
fn default_of(spec: &Value) -> Value {
    let opts = spec.get(1).and_then(Value::as_object);
    if let Some(d) = opts.and_then(|o| o.get("default")).filter(|d| !d.is_null()) {
        return d.clone();
    }
    let first_option = || opts.and_then(|o| o.get("options")).and_then(Value::as_array).and_then(|a| a.first());
    match spec.get(0) {
        Some(Value::Array(list)) => list.first().cloned().unwrap_or(Value::Null),
        Some(Value::String(t)) => match t.as_str() {
            "INT" | "FLOAT" => json!(0),
            "BOOLEAN" => json!(false),
            "STRING" => json!(""),
            "COMBO" => first_option().cloned().unwrap_or(Value::Null),
            "COMFY_DYNAMICCOMBO_V3" => first_option().and_then(|o| o.get("key")).cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

/// The inputs of one section (`required`, `optional`) of an `input` object, in the order the class
/// declares them: `order` is the class's `input_order` (the JSON object itself is read without its
/// order). Without it, the order is the object's (alphabetical).
fn ordered<'a>(inputs: &'a Value, order: Option<&Value>, section: &str) -> Vec<(&'a str, &'a Value)> {
    let Some(specs) = inputs[section].as_object() else { return Vec::new() };
    let mut v: Vec<(&str, &Value)> = Vec::new();
    for name in order.and_then(|o| o[section].as_array()).into_iter().flatten().filter_map(Value::as_str) {
        if let Some((k, s)) = specs.get_key_value(name) {
            v.push((k.as_str(), s));
        }
    }
    for (name, s) in specs {
        if !v.iter().any(|(n, _)| *n == name) {
            v.push((name, s));
        }
    }
    v
}

/// Reads a node's widget values: by name when the editor saved names, else by position.
struct Values<'a> {
    named: Option<&'a Map<String, Value>>,
    list: &'a [Value],
    pos: usize,
}

impl Values<'_> {
    fn by_name(&self) -> bool {
        self.named.is_some()
    }

    fn take(&mut self, name: &str) -> Option<Value> {
        let v = match self.named {
            Some(m) => m.get(name).cloned(),
            None => {
                self.pos += 1;
                self.list.get(self.pos - 1).cloned()
            }
        };
        v.filter(|v| !v.is_null())
    }

    /// An entry the editor stores but the prompt leaves out (a control_after_generate mode, an
    /// upload button's value).
    fn skip(&mut self) {
        if self.named.is_none() {
            self.pos += 1;
        }
    }
}

/// One level of the graph: the top level, or the inside of one subgraph instance.
struct Scope<'a> {
    /// Prefix of the API ids of this level's nodes: empty at the top, `<instance id>:` inside.
    prefix: String,
    nodes: HashMap<String, &'a Value>,
    /// Node ids in the file's order.
    order: Vec<String>,
    links: HashMap<String, Link>,
    /// The subgraph definition this level is the inside of, and its instance (parent scope, id).
    def: Option<&'a Value>,
    parent: Option<(usize, String)>,
    /// The scopes of this level's instances, by instance id.
    children: HashMap<String, usize>,
}

struct Converter<'a> {
    info: &'a Map<String, Value>,
    /// Subgraph definitions by id (a node whose type is one of these ids is an instance).
    defs: HashMap<String, &'a Value>,
    scopes: Vec<Scope<'a>>,
}

impl<'a> Converter<'a> {
    /// Indexes one level and, recursively, the inside of each of its running instances.
    fn build(
        &mut self,
        prefix: String,
        graph: &'a Value,
        def: Option<&'a Value>,
        parent: Option<(usize, String)>,
        stack: &mut Vec<String>,
    ) -> Result<usize, String> {
        let idx = self.scopes.len();
        let mut scope = Scope {
            prefix: prefix.clone(),
            nodes: HashMap::new(),
            order: Vec::new(),
            links: HashMap::new(),
            def,
            parent,
            children: HashMap::new(),
        };
        for n in graph["nodes"].as_array().into_iter().flatten() {
            let Some(id) = id_text(&n["id"]) else {
                return Err("a node of the graph has no id".into());
            };
            scope.order.push(id.clone());
            scope.nodes.insert(id, n);
        }
        for l in graph["links"].as_array().into_iter().flatten() {
            if let Some((id, link)) = parse_link(l) {
                scope.links.insert(id, link);
            }
        }
        self.scopes.push(scope);
        let ids = self.scopes[idx].order.clone();
        for id in ids {
            let n: &'a Value = *self.scopes[idx].nodes.get(&id).ok_or("node lost")?;
            let ty = n["type"].as_str().unwrap_or("");
            let Some(&d) = self.defs.get(ty) else { continue };
            // a muted or bypassed instance never runs: its inside is not emitted
            if matches!(mode(n), 2 | 4) {
                continue;
            }
            if stack.iter().any(|s| s == ty) {
                return Err(format!("the subgraph “{}” contains itself", d["name"].as_str().unwrap_or(ty)));
            }
            stack.push(ty.to_string());
            let child = self.build(format!("{prefix}{id}:"), d, Some(d), Some((idx, id.clone())), stack)?;
            stack.pop();
            self.scopes[idx].children.insert(id, child);
        }
        Ok(idx)
    }

    /// Every running node of every level as an API node, settings first, then links.
    fn emit(&self) -> Result<Value, String> {
        let mut out = Map::new();
        let mut problems: Vec<String> = Vec::new();
        for (si, scope) in self.scopes.iter().enumerate() {
            for id in &scope.order {
                let n = scope.nodes[id];
                let ty = n["type"].as_str().unwrap_or("");
                if VIRTUAL.contains(&ty) || self.defs.contains_key(ty) || matches!(mode(n), 2 | 4) {
                    continue;
                }
                let api_id = format!("{}{}", scope.prefix, id);
                let title = n["title"].as_str().unwrap_or(ty);
                let Some(info) = self.info.get(ty) else {
                    let shown = if ty.is_empty() { "(no type)".to_string() } else { format!("“{ty}”") };
                    problems.push(format!(
                        "The ComfyUI server has no node {shown} (node {api_id}, “{title}”); install the custom node pack that provides it"
                    ));
                    continue;
                };
                let mut inputs = Map::new();
                if let Err(e) = self.widgets(n, info, &mut inputs) {
                    problems.push(format!("Node {api_id} ({ty}, “{title}”): {e}"));
                    continue;
                }
                for input in n["inputs"].as_array().into_iter().flatten() {
                    let Some(name) = input["name"].as_str().filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let Some(link) = id_text(&input["link"]) else { continue };
                    match self.resolve_link(si, &link, 0)? {
                        Source::Link(from, slot) => {
                            inputs.insert(name.to_string(), json!([from, slot]));
                        }
                        Source::Value(v) => {
                            inputs.insert(name.to_string(), v);
                        }
                        Source::None => {}
                    }
                }
                out.insert(api_id, json!({"class_type": ty, "inputs": inputs, "_meta": {"title": title}}));
            }
        }
        if problems.is_empty() {
            Ok(Value::Object(out))
        } else {
            Err(problems.join(". "))
        }
    }

    /// The node's widget values as API inputs.
    fn widgets(&self, n: &Value, info: &Value, out: &mut Map<String, Value>) -> Result<(), String> {
        let list: &[Value] = n["widgets_values"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let mut vals = Values {
            named: n["widgets_values_named"].as_object(),
            list,
            pos: 0,
        };
        self.collect(&info["input"], info.get("input_order"), "", &mut vals, n, out)
    }

    /// The widgets of an `input` object (a class's, or a dynamic combo option's), written to `out`
    /// as `prefix` + name, in declaration order; the hidden section never reaches the prompt.
    fn collect(
        &self,
        inputs: &Value,
        order: Option<&Value>,
        prefix: &str,
        vals: &mut Values,
        node: &Value,
        out: &mut Map<String, Value>,
    ) -> Result<(), String> {
        for section in ["required", "optional"] {
            let specs = ordered(inputs, order, section);
            // read by position, the order must be known: a dynamic combo's option carries none
            if !vals.by_name() && order.is_none() && specs.iter().filter(|(_, s)| widget_kind(s).is_some()).count() > 1 {
                return Err(format!(
                    "the file was saved by an editor that does not name the settings, and the order of the settings under “{}” is not known; open the workflow in a recent editor and save it again",
                    prefix.trim_end_matches('.')
                ));
            }
            for (name, spec) in specs {
                let Some(kind) = widget_kind(spec) else { continue };
                let key = format!("{prefix}{name}");
                let opts = spec.get(1).and_then(Value::as_object);
                let flag = |k: &str| opts.is_some_and(|o| o.get(k).is_some_and(|v| v.as_bool() == Some(true) || v.is_string()));
                match kind {
                    Kind::Plain | Kind::Combo => {
                        let v = vals.take(&key).or_else(|| Some(default_of(spec)).filter(|d| !d.is_null()));
                        // the extra entries the editor stores after the value
                        if flag("control_after_generate") {
                            vals.skip();
                        }
                        if ["image_upload", "video_upload", "audio_upload"].iter().any(|k| flag(k)) {
                            vals.skip();
                        }
                        if let Some(v) = v {
                            out.insert(key, v);
                        }
                    }
                    Kind::Dynamic => {
                        let Some(v) = vals.take(&key).or_else(|| Some(default_of(spec)).filter(|d| !d.is_null())) else {
                            continue;
                        };
                        let options = opts.and_then(|o| o.get("options")).and_then(Value::as_array);
                        match options.into_iter().flatten().find(|o| o["key"] == v) {
                            Some(o) => self.collect(&o["inputs"], None, &format!("{key}."), vals, node, out)?,
                            // the choice is not one the server offers: by position, what follows cannot be placed
                            None if !vals.by_name() => {
                                let shown = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
                                return Err(format!("“{shown}” is not a choice the ComfyUI server offers for {key}"));
                            }
                            None => {}
                        }
                        out.insert(key, v);
                    }
                    Kind::Rows => {
                        // rows added on the canvas: the named entries under "<name>.", else the
                        // node's own inputs under that name that carry a widget, in order
                        let under = format!("{key}.");
                        match vals.named {
                            Some(m) => {
                                for (k, v) in m.iter().filter(|(k, v)| k.starts_with(&under) && !v.is_null()) {
                                    out.insert(k.clone(), v.clone());
                                }
                            }
                            None => {
                                for input in node["inputs"].as_array().into_iter().flatten() {
                                    let n = input["name"].as_str().unwrap_or("");
                                    if n.starts_with(&under) && input.get("widget").is_some() {
                                        if let Some(v) = vals.take(n) {
                                            out.insert(n.to_string(), v);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn resolve_link(&self, scope: usize, link: &str, depth: usize) -> Result<Source, String> {
        match self.scopes[scope].links.get(link) {
            Some(l) => self.resolve(scope, &l.from.clone(), l.from_slot, depth + 1),
            None => Ok(Source::None),
        }
    }

    /// What output `slot` of `node` really is, once reroutes, bypassed nodes, primitives and
    /// subgraph boundaries are crossed.
    fn resolve(&self, scope: usize, node: &str, slot: usize, depth: usize) -> Result<Source, String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "the graph's links go round in circles (a chain of more than {MAX_DEPTH} reroutes or bypassed nodes)"
            ));
        }
        let sc = &self.scopes[scope];
        if node == SUBGRAPH_INPUT {
            // the subgraph's input `slot`: what feeds the instance's input of that name outside,
            // else the instance's own value for it
            let (Some(def), Some((parent, inst_id))) = (sc.def, sc.parent.as_ref()) else {
                return Ok(Source::None);
            };
            let Some(inst) = self.scopes[*parent].nodes.get(inst_id) else {
                return Ok(Source::None);
            };
            let def_inputs = def["inputs"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let name = def_inputs.get(slot).and_then(|i| i["name"].as_str()).unwrap_or("");
            let inst_inputs = inst["inputs"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let input = inst_inputs.iter().find(|i| i["name"].as_str() == Some(name)).or_else(|| {
                if inst_inputs.len() == def_inputs.len() {
                    inst_inputs.get(slot)
                } else {
                    None
                }
            });
            if let Some(link) = input.and_then(|i| id_text(&i["link"])) {
                return self.resolve_link(*parent, &link, depth + 1);
            }
            return Ok(match self.instance_value(scope, slot) {
                Some(v) => Source::Value(v),
                None => Source::None,
            });
        }
        let Some(n) = sc.nodes.get(node) else { return Ok(Source::None) };
        let ty = n["type"].as_str().unwrap_or("");
        match mode(n) {
            2 => return Ok(Source::None),
            4 => return self.bypass(scope, n, slot, depth),
            _ => {}
        }
        match ty {
            "Reroute" => match n["inputs"].get(0).and_then(|i| id_text(&i["link"])) {
                Some(link) => self.resolve_link(scope, &link, depth + 1),
                None => Ok(Source::None),
            },
            "PrimitiveNode" => Ok(match n["widgets_values"].get(0) {
                Some(v) if !v.is_null() => Source::Value(v.clone()),
                _ => Source::None,
            }),
            "Note" | "MarkdownNote" => Ok(Source::None),
            _ if self.defs.contains_key(ty) => {
                // an instance: the inner node that serves the subgraph's output `slot`
                let Some(&child) = sc.children.get(node) else { return Ok(Source::None) };
                let inner = self.scopes[child].links.values().find(|l| l.to == SUBGRAPH_OUTPUT && l.to_slot == slot);
                match inner {
                    Some(l) => self.resolve(child, &l.from.clone(), l.from_slot, depth + 1),
                    None => Ok(Source::None),
                }
            }
            _ => Ok(Source::Link(format!("{}{}", sc.prefix, node), slot)),
        }
    }

    /// A bypassed node's output `slot` is served by its input of the same type: the one at the
    /// same index first, else the first one.
    fn bypass(&self, scope: usize, n: &Value, slot: usize, depth: usize) -> Result<Source, String> {
        let want = n["outputs"][slot]["type"].as_str().unwrap_or("*");
        let inputs = n["inputs"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        for i in std::iter::once(slot).chain(0..inputs.len()) {
            let Some(input) = inputs.get(i) else { continue };
            if !same_type(input["type"].as_str().unwrap_or("*"), want) {
                continue;
            }
            return match id_text(&input["link"]) {
                Some(link) => self.resolve_link(scope, &link, depth + 1),
                None => Ok(Source::None),
            };
        }
        Ok(Source::None)
    }

    /// The value the instance of `scope` carries for the subgraph's input `k`, when that input
    /// is a setting on the instance: by name when the editor saved names, else by position among
    /// the subgraph's inputs that are settings.
    fn instance_value(&self, scope: usize, k: usize) -> Option<Value> {
        let sc = &self.scopes[scope];
        let (def, (parent, inst_id)) = (sc.def?, sc.parent.as_ref()?);
        let inst = self.scopes[*parent].nodes.get(inst_id)?;
        let name = def["inputs"][k]["name"].as_str()?;
        let v = match inst["widgets_values_named"].as_object() {
            Some(named) => named.get(name).cloned(),
            None => {
                let pos = self.def_widgets(scope).iter().position(|&i| i == k)?;
                inst["widgets_values"].as_array()?.get(pos).cloned()
            }
        };
        v.filter(|v| !v.is_null())
    }

    /// Which inputs of the subgraph of `scope` are settings on its instances: those of a widget
    /// type that feed, inside, at least one input carrying a widget. (An input of such a type that
    /// only feeds sockets, a math expression's values say, stays a socket on the instance.)
    fn def_widgets(&self, scope: usize) -> Vec<usize> {
        let sc = &self.scopes[scope];
        let Some(def) = sc.def else { return Vec::new() };
        let feeds_widget = |k: usize| {
            sc.links.values().any(|l| {
                l.from == SUBGRAPH_INPUT
                    && l.from_slot == k
                    && sc
                        .nodes
                        .get(&l.to)
                        .and_then(|n| n["inputs"].get(l.to_slot))
                        .is_some_and(|i| i.get("widget").is_some())
            })
        };
        def["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter(|(k, input)| input["type"].as_str().is_some_and(|t| WIDGET_TYPES.contains(&t)) && feeds_widget(*k))
            .map(|(k, _)| k)
            .collect()
    }
}

/// Save the image batch before video compression. Leave a shared CreateVideo in place.
pub fn frames(mut graph: Value) -> Result<Value, String> {
    if !is_api_format(&graph) {
        return Err("Choose a ComfyUI workflow exported as API JSON.".into());
    }
    let nodes = graph.as_object_mut().unwrap();
    let mut created = Vec::new();
    for (id, node) in nodes.iter() {
        let class = node["class_type"].as_str().unwrap();
        let lower = class.to_lowercase();
        if ["install", "download", "executecommand", "python", "manager"]
            .iter()
            .any(|key| lower.contains(key))
        {
            return Err(format!("Cannot import {class}. Remove nodes that fetch or run code."));
        }
        if class != "SaveVideo" {
            continue;
        }
        let video = &node["inputs"]["video"];
        let reason = "Only a finished video is available. Connect SaveVideo to CreateVideo with an images input, or save the images directly.";
        let source = video[0].as_str().ok_or(reason)?;
        let create = &nodes.get(source).ok_or(reason)?;
        let images = &create["inputs"]["images"];
        if create["class_type"] != "CreateVideo" || video[1] != 0 || !images[0].as_str().is_some_and(|k| nodes.contains_key(k)) || !images[1].is_u64()
        {
            return Err(reason.into());
        }
        created.push((id.clone(), source.to_string(), images.clone()));
    }
    for (id, source, images) in created {
        nodes.insert(id,json!({"class_type":"SaveImageAdvanced","inputs":{"images":images,"filename_prefix":"frames","format":"png","format.bit_depth":"16-bit","format.input_color_space":"sRGB"}}));
        if !nodes
            .values()
            .any(|n| n["inputs"].as_object().into_iter().flatten().any(|(_, v)| v[0] == source))
        {
            nodes.remove(&source);
        }
    }
    if super::manifest::Manifest::discover(&graph, "import").outputs.is_empty() {
        return Err("No image output. Save frames with SaveImage or connect SaveVideo to CreateVideo. A finished video alone cannot be read.".into());
    }
    Ok(graph)
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A small `/object_info`: a loader with a legacy combo, a text encoder, a sampler with a seed
    /// (control_after_generate), an image loader (upload button), a decoder, a scaler, a saver, a
    /// legacy primitive, a video saver with nested dynamic combos, a switch on match types, a
    /// class with a `widgetType` on a comma-joined type and one with `forceInput`.
    fn info() -> Value {
        json!({
            "CheckpointLoaderSimple": {"input": {"required": {"ckpt_name": [["a.safetensors", "b.safetensors"]]}}, "input_order": {"required": ["ckpt_name"]}, "output": ["MODEL", "CLIP", "VAE"]},
            "CLIPTextEncode": {"input": {"required": {"text": ["STRING", {"multiline": true}], "clip": ["CLIP"]}}, "input_order": {"required": ["text", "clip"]}, "output": ["CONDITIONING"]},
            "KSampler": {"input": {"required": {
                "model": ["MODEL"], "seed": ["INT", {"default": 0, "control_after_generate": true}], "steps": ["INT", {"default": 20}], "cfg": ["FLOAT", {"default": 8.0}],
                "sampler_name": [["euler", "dpmpp_2m"]], "scheduler": [["normal", "karras"]], "positive": ["CONDITIONING"], "negative": ["CONDITIONING"],
                "latent_image": ["LATENT"], "denoise": ["FLOAT", {"default": 1.0}]}},
                "input_order": {"required": ["model", "seed", "steps", "cfg", "sampler_name", "scheduler", "positive", "negative", "latent_image", "denoise"]}, "output": ["LATENT"]},
            "LoadImage": {"input": {"required": {"image": [["a.png"], {"image_upload": true}]}}, "input_order": {"required": ["image"]}, "output": ["IMAGE", "MASK"]},
            "VAEDecode": {"input": {"required": {"samples": ["LATENT"], "vae": ["VAE"]}}, "input_order": {"required": ["samples", "vae"]}, "output": ["IMAGE"]},
            "ImageScaleBy": {"input": {"required": {"image": ["IMAGE"], "upscale_method": [["nearest-exact", "bilinear"]], "scale_by": ["FLOAT", {"default": 1.0}]}},
                "input_order": {"required": ["image", "upscale_method", "scale_by"]}, "output": ["IMAGE"]},
            "ImageCompositeMasked": {"input": {"required": {"mask": ["MASK"], "image": ["IMAGE"]}}, "input_order": {"required": ["mask", "image"]}, "output": ["IMAGE"]},
            "SaveImage": {"input": {"required": {"images": ["IMAGE"], "filename_prefix": ["STRING", {"default": "ComfyUI"}]}, "hidden": {"prompt": "PROMPT"}},
                "input_order": {"required": ["images", "filename_prefix"], "hidden": ["prompt"]}, "output": [], "output_node": true},
            "PrimitiveInt": {"input": {"required": {"value": ["INT", {"control_after_generate": "fixed"}]}}, "input_order": {"required": ["value"]}, "output": ["INT"]},
            "PrimitiveString": {"input": {"required": {"value": ["STRING", {}]}}, "input_order": {"required": ["value"]}, "output": ["STRING"]},
            "SaveVideo": {"input": {"required": {"video": ["VIDEO"], "filename_prefix": ["STRING", {"default": "video/ComfyUI"}],
                "format": ["COMFY_DYNAMICCOMBO_V3", {"options": [
                    {"key": "auto", "inputs": {"required": {"codec": ["COMFY_DYNAMICCOMBO_V3", {"options": [
                        {"key": "auto", "inputs": {"required": {}}},
                        {"key": "h264", "inputs": {"required": {}, "optional": {"crf": ["FLOAT", {"default": 18.0}]}}}]}]}}},
                    {"key": "mp4", "inputs": {"required": {}}}]}]}},
                "input_order": {"required": ["video", "filename_prefix", "format"]}, "output": ["VIDEO"]},
            "SaveImageAdvanced": {"input": {"required": {"images": ["IMAGE"], "format": ["COMFY_DYNAMICCOMBO_V3", {"options": [
                    {"key": "png", "inputs": {"required": {"bit_depth": ["COMBO", {"default": "8-bit", "options": ["8-bit", "16-bit"]}], "input_color_space": ["COMBO", {"default": "sRGB", "options": ["sRGB"]}]}}}]}]}},
                "input_order": {"required": ["images", "format"]}, "output": ["IMAGE"]},
            "ComfySwitchNode": {"input": {"required": {"switch": ["BOOLEAN", {}]}, "optional": {"on_false": ["COMFY_MATCHTYPE_V3", {}], "on_true": ["COMFY_MATCHTYPE_V3", {}]}},
                "input_order": {"required": ["switch"], "optional": ["on_false", "on_true"]}, "output": ["COMFY_MATCHTYPE_V3"]},
            "LTXVEmptyLatentAudio": {"input": {"required": {"frames_number": ["INT", {"default": 97}], "frame_rate": ["FLOAT,INT", {"default": 25.0, "widgetType": "FLOAT"}], "batch_size": ["INT", {"default": 1}]}},
                "input_order": {"required": ["frames_number", "frame_rate", "batch_size"]}, "output": ["LATENT"]},
            "TextGenerate": {"input": {"required": {"prompt": ["STRING", {"multiline": true}]}, "optional": {"system_prompt": ["STRING", {"forceInput": true}]}},
                "input_order": {"required": ["prompt"], "optional": ["system_prompt"]}, "output": ["STRING"]},
        })
    }

    /// A node of the editor's format. `inputs`: (name, type, link id, is a widget); `outputs`: (name, type).
    fn node(id: i64, ty: &str, mode: i64, inputs: &[(&str, &str, Option<i64>, bool)], outputs: &[(&str, &str)], widgets: Value) -> Value {
        let inputs: Vec<Value> = inputs
            .iter()
            .map(|(name, t, link, widget)| {
                let mut i = json!({"name": name, "type": t, "link": link});
                if *widget {
                    i["widget"] = json!({"name": name});
                }
                i
            })
            .collect();
        let outputs: Vec<Value> = outputs.iter().map(|(name, t)| json!({"name": name, "type": t, "links": []})).collect();
        let mut n = json!({"id": id, "type": ty, "mode": mode, "inputs": inputs, "outputs": outputs, "properties": {}});
        if !widgets.is_null() {
            n["widgets_values"] = widgets;
        }
        n
    }

    fn link(id: i64, from: i64, from_slot: i64, to: i64, to_slot: i64, ty: &str) -> Value {
        json!([id, from, from_slot, to, to_slot, ty])
    }

    fn graph(nodes: Vec<Value>, links: Vec<Value>) -> Value {
        json!({"id": "g", "revision": 0, "last_node_id": 99, "last_link_id": 99, "nodes": nodes, "links": links, "groups": [], "config": {}, "extra": {}, "version": 0.4})
    }

    fn convert(g: &Value) -> Value {
        ui_to_api(g, &info()).unwrap()
    }

    #[test]
    fn save_before_encoding() {
        let mut g = json!({"1":{"class_type":"LoadImage","inputs":{}},"2":{"class_type":"CreateVideo","inputs":{"images":["1",0]}},"3":{"class_type":"SaveVideo","inputs":{"video":["2",0]}}});
        let out = frames(g.clone()).unwrap();
        assert_eq!(out["3"]["inputs"]["images"], json!(["1", 0]));
        assert_eq!(out["3"]["class_type"], "SaveImageAdvanced");
        assert!(out.get("2").is_none());
        g["2"]["class_type"] = json!("LoadVideo");
        assert!(frames(g).unwrap_err().contains("finished video"));
    }
    #[test]
    fn formats_are_told_apart() {
        let ui = graph(
            vec![node(1, "CheckpointLoaderSimple", 0, &[], &[("MODEL", "MODEL")], json!(["a.safetensors"]))],
            vec![],
        );
        assert!(is_ui_format(&ui) && !is_api_format(&ui));
        let api = convert(&ui);
        assert!(is_api_format(&api) && !is_ui_format(&api));
        assert!(!is_api_format(&json!({})) && !is_api_format(&json!({"1": {"inputs": {}}})) && !is_ui_format(&json!({"nodes": []})));
        assert!(ui_to_api(&api, &info())
            .unwrap_err()
            .contains("not a workflow saved from the ComfyUI editor"));
        assert!(ui_to_api(&ui, &json!({})).unwrap_err().contains("/object_info"));
    }

    /// Two linked nodes: the link lands under the input's name, the widgets under theirs, the
    /// title (or the type) in _meta, and nothing of the canvas (positions, groups) remains.
    #[test]
    fn two_linked_nodes() {
        let mut enc = node(
            2,
            "CLIPTextEncode",
            0,
            &[("text", "STRING", None, true), ("clip", "CLIP", Some(5), false)],
            &[("CONDITIONING", "CONDITIONING")],
            json!(["a cat"]),
        );
        enc["title"] = json!("Prompt");
        let g = graph(
            vec![
                node(
                    1,
                    "CheckpointLoaderSimple",
                    0,
                    &[],
                    &[("MODEL", "MODEL"), ("CLIP", "CLIP"), ("VAE", "VAE")],
                    json!(["b.safetensors"]),
                ),
                enc,
            ],
            vec![link(5, 1, 1, 2, 1, "CLIP")],
        );
        let api = convert(&g);
        assert_eq!(
            api,
            json!({
                "1": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "b.safetensors"}, "_meta": {"title": "CheckpointLoaderSimple"}},
                "2": {"class_type": "CLIPTextEncode", "inputs": {"text": "a cat", "clip": ["1", 1]}, "_meta": {"title": "Prompt"}}
            })
        );
    }

    /// By position, a seed's control mode and an upload button each take one entry after their
    /// widget and are left out of the prompt; a missing trailing value takes the class's default.
    /// By name, the same values come out whatever the extras are called.
    #[test]
    fn seed_control_and_upload_take_one_entry() {
        let sampler = |w: Value| node(3, "KSampler", 0, &[("model", "MODEL", None, false)], &[("LATENT", "LATENT")], w);
        let g = graph(
            vec![
                sampler(json!([5, "randomize", 20, 7.5, "euler", "karras"])),
                node(4, "LoadImage", 0, &[], &[("IMAGE", "IMAGE"), ("MASK", "MASK")], json!(["x.png", "image"])),
                node(5, "PrimitiveInt", 0, &[], &[("INT", "INT")], json!([15, "fixed"])),
            ],
            vec![],
        );
        let api = convert(&g);
        assert_eq!(
            api["3"]["inputs"],
            json!({"seed": 5, "steps": 20, "cfg": 7.5, "sampler_name": "euler", "scheduler": "karras", "denoise": 1.0})
        );
        assert_eq!(api["4"]["inputs"], json!({"image": "x.png"}));
        assert_eq!(api["5"]["inputs"], json!({"value": 15}));
        // named: the control widget is called after the flag's string when it is one ("fixed")
        let mut named = sampler(json!([5, "randomize", 20, 7.5, "euler", "karras", 0.5]));
        named["widgets_values_named"] = json!({"seed": 5, "control_after_generate": "randomize", "steps": 20, "cfg": 7.5, "sampler_name": "euler", "scheduler": "karras", "denoise": 0.5});
        let mut prim = node(5, "PrimitiveInt", 0, &[], &[("INT", "INT")], json!([15, "fixed"]));
        prim["widgets_values_named"] = json!({"value": 15, "fixed": "fixed"});
        let api = convert(&graph(vec![named, prim], vec![]));
        assert_eq!(
            api["3"]["inputs"],
            json!({"seed": 5, "steps": 20, "cfg": 7.5, "sampler_name": "euler", "scheduler": "karras", "denoise": 0.5})
        );
        assert_eq!(api["5"]["inputs"], json!({"value": 15}));
    }

    /// A muted node goes, and what read its outputs loses that input (its own widget value stays).
    #[test]
    fn muted_node_drops_its_links() {
        let g = graph(
            vec![
                node(
                    1,
                    "CheckpointLoaderSimple",
                    0,
                    &[],
                    &[("MODEL", "MODEL"), ("CLIP", "CLIP"), ("VAE", "VAE")],
                    json!(["a.safetensors"]),
                ),
                node(
                    2,
                    "CLIPTextEncode",
                    2,
                    &[("text", "STRING", None, true), ("clip", "CLIP", Some(10), false)],
                    &[("CONDITIONING", "CONDITIONING")],
                    json!(["muted"]),
                ),
                node(
                    3,
                    "KSampler",
                    0,
                    &[
                        ("model", "MODEL", Some(11), false),
                        ("positive", "CONDITIONING", Some(12), false),
                        ("seed", "INT", Some(13), true),
                    ],
                    &[("LATENT", "LATENT")],
                    json!([1, "fixed", 20, 8.0, "euler", "normal", 1.0]),
                ),
                node(4, "PrimitiveInt", 2, &[], &[("INT", "INT")], json!([99, "fixed"])),
            ],
            vec![
                link(10, 1, 1, 2, 1, "CLIP"),
                link(11, 1, 0, 3, 0, "MODEL"),
                link(12, 2, 0, 3, 1, "CONDITIONING"),
                link(13, 4, 0, 3, 2, "INT"),
            ],
        );
        let api = convert(&g);
        assert!(api.get("2").is_none() && api.get("4").is_none());
        assert_eq!(
            api["3"]["inputs"],
            json!({"model": ["1", 0], "seed": 1, "steps": 20, "cfg": 8.0, "sampler_name": "euler", "scheduler": "normal", "denoise": 1.0})
        );
    }

    /// A bypassed node goes and its outputs are served by its input of the same type: the one at
    /// the same index, else the first one of that type; none of that type, the input is lost.
    #[test]
    fn bypassed_node_is_crossed() {
        let g = graph(
            vec![
                node(1, "LoadImage", 0, &[], &[("IMAGE", "IMAGE"), ("MASK", "MASK")], json!(["x.png", "image"])),
                node(
                    2,
                    "ImageScaleBy",
                    4,
                    &[("image", "IMAGE", Some(10), false)],
                    &[("IMAGE", "IMAGE")],
                    json!(["bilinear", 2.0]),
                ),
                // the output's index points at a MASK input: the IMAGE input is the second one
                node(
                    3,
                    "ImageCompositeMasked",
                    4,
                    &[("mask", "MASK", Some(11), false), ("image", "IMAGE", Some(12), false)],
                    &[("IMAGE", "IMAGE")],
                    Value::Null,
                ),
                node(4, "SaveImage", 0, &[("images", "IMAGE", Some(13), false)], &[], json!(["out"])),
                // no IMAGE input to cross to: the saver loses its input
                node(
                    5,
                    "VAEDecode",
                    4,
                    &[("samples", "LATENT", None, false), ("vae", "VAE", None, false)],
                    &[("IMAGE", "IMAGE")],
                    Value::Null,
                ),
                node(6, "SaveImage", 0, &[("images", "IMAGE", Some(14), false)], &[], json!(["out2"])),
            ],
            vec![
                link(10, 1, 0, 2, 0, "IMAGE"),
                link(11, 1, 1, 3, 0, "MASK"),
                link(12, 2, 0, 3, 1, "IMAGE"),
                link(13, 3, 0, 4, 0, "IMAGE"),
                link(14, 5, 0, 6, 0, "IMAGE"),
            ],
        );
        let api = convert(&g);
        assert_eq!(api.as_object().unwrap().keys().collect::<Vec<_>>(), ["1", "4", "6"]);
        assert_eq!(api["4"]["inputs"], json!({"images": ["1", 0], "filename_prefix": "out"}));
        assert_eq!(api["6"]["inputs"], json!({"filename_prefix": "out2"}));
    }

    /// Reroutes pass their input through, however many in a row.
    #[test]
    fn reroute_chain() {
        let reroute = |id: i64, link_in: i64| node(id, "Reroute", 0, &[("", "*", Some(link_in), false)], &[("", "CLIP")], Value::Null);
        let g = graph(
            vec![
                node(
                    1,
                    "CheckpointLoaderSimple",
                    0,
                    &[],
                    &[("MODEL", "MODEL"), ("CLIP", "CLIP"), ("VAE", "VAE")],
                    json!(["a.safetensors"]),
                ),
                reroute(10, 20),
                reroute(11, 21),
                node(
                    2,
                    "CLIPTextEncode",
                    0,
                    &[("text", "STRING", None, true), ("clip", "CLIP", Some(22), false)],
                    &[("CONDITIONING", "CONDITIONING")],
                    json!(["hi"]),
                ),
                // a reroute with nothing behind it
                reroute(12, 23),
                node(
                    3,
                    "CLIPTextEncode",
                    0,
                    &[("text", "STRING", None, true), ("clip", "CLIP", Some(24), false)],
                    &[("CONDITIONING", "CONDITIONING")],
                    json!(["lost"]),
                ),
            ],
            vec![
                link(20, 1, 1, 10, 0, "CLIP"),
                link(21, 10, 0, 11, 0, "CLIP"),
                link(22, 11, 0, 2, 1, "CLIP"),
                link(24, 12, 0, 3, 1, "CLIP"),
            ],
        );
        let api = convert(&g);
        assert_eq!(api.as_object().unwrap().keys().collect::<Vec<_>>(), ["1", "2", "3"]);
        assert_eq!(api["2"]["inputs"], json!({"text": "hi", "clip": ["1", 1]}));
        assert_eq!(api["3"]["inputs"], json!({"text": "lost"}));
    }

    /// A legacy PrimitiveNode writes its value into every widget it feeds, through reroutes too.
    #[test]
    fn primitive_node_writes_its_value() {
        let g = graph(
            vec![
                node(20, "PrimitiveNode", 0, &[], &[("INT", "INT")], json!([42, "fixed"])),
                node(21, "Reroute", 0, &[("", "*", Some(31), false)], &[("", "INT")], Value::Null),
                node(
                    3,
                    "KSampler",
                    0,
                    &[
                        ("model", "MODEL", None, false),
                        ("seed", "INT", Some(30), true),
                        ("steps", "INT", Some(32), true),
                    ],
                    &[("LATENT", "LATENT")],
                    json!([1, "fixed", 20, 8.0, "euler", "normal", 1.0]),
                ),
            ],
            vec![link(30, 20, 0, 3, 1, "INT"), link(31, 20, 0, 21, 0, "INT"), link(32, 21, 0, 3, 2, "INT")],
        );
        let api = convert(&g);
        assert_eq!(api.as_object().unwrap().keys().collect::<Vec<_>>(), ["3"]);
        assert_eq!(api["3"]["inputs"]["seed"], json!(42));
        assert_eq!(api["3"]["inputs"]["steps"], json!(42));
    }

    /// A subgraph definition: `clip` (socket) and `text` (a setting on the instance, promoted
    /// from the encoder's widget) in, the encoder's conditioning out, with an inner reroute.
    fn text_subgraph() -> Value {
        json!({
            "id": "sub-text", "version": 1, "name": "Encode text",
            "inputNode": {"id": -10}, "outputNode": {"id": -20},
            "inputs": [{"id": "i0", "name": "clip", "type": "CLIP", "linkIds": [1]}, {"id": "i1", "name": "text", "type": "STRING", "linkIds": [2]}],
            "outputs": [{"id": "o0", "name": "CONDITIONING", "type": "CONDITIONING", "linkIds": [3]}],
            "widgets": [],
            "nodes": [
                node(100, "CLIPTextEncode", 0, &[("text", "STRING", Some(2), true), ("clip", "CLIP", Some(4), false)], &[("CONDITIONING", "CONDITIONING")], json!(["inner default"])),
                node(101, "Reroute", 0, &[("", "*", Some(1), false)], &[("", "CLIP")], Value::Null),
            ],
            "links": [
                {"id": 1, "origin_id": -10, "origin_slot": 0, "target_id": 101, "target_slot": 0, "type": "CLIP"},
                {"id": 4, "origin_id": 101, "origin_slot": 0, "target_id": 100, "target_slot": 1, "type": "CLIP"},
                {"id": 2, "origin_id": -10, "origin_slot": 1, "target_id": 100, "target_slot": 0, "type": "STRING"},
                {"id": 3, "origin_id": 100, "origin_slot": 0, "target_id": -20, "target_slot": 0, "type": "CONDITIONING"}
            ],
            "groups": [], "extra": {}
        })
    }

    /// Instances are flattened to `<instance>:<inner>`; the subgraph's inputs resolve to what feeds
    /// the instance outside, or to the instance's own value; its outputs to the inner origin.
    #[test]
    fn subgraph_flattened() {
        let loader = node(
            1,
            "CheckpointLoaderSimple",
            0,
            &[],
            &[("MODEL", "MODEL"), ("CLIP", "CLIP"), ("VAE", "VAE")],
            json!(["a.safetensors"]),
        );
        // the instance: clip linked, text set on the instance (by position)
        let inst = node(
            2,
            "sub-text",
            0,
            &[("clip", "CLIP", Some(10), false), ("text", "STRING", None, true)],
            &[("CONDITIONING", "CONDITIONING")],
            json!(["hello"]),
        );
        let sampler = |links: (i64, i64)| {
            node(
                3,
                "KSampler",
                0,
                &[
                    ("model", "MODEL", Some(links.0), false),
                    ("positive", "CONDITIONING", Some(links.1), false),
                ],
                &[("LATENT", "LATENT")],
                json!([1, "fixed", 20, 8.0, "euler", "normal", 1.0]),
            )
        };
        let mut g = graph(
            vec![loader.clone(), inst, sampler((11, 12))],
            vec![
                link(10, 1, 1, 2, 0, "CLIP"),
                link(11, 1, 0, 3, 0, "MODEL"),
                link(12, 2, 0, 3, 1, "CONDITIONING"),
            ],
        );
        g["definitions"] = json!({"subgraphs": [text_subgraph()]});
        let api = convert(&g);
        assert_eq!(api.as_object().unwrap().keys().collect::<Vec<_>>(), ["1", "2:100", "3"]);
        assert_eq!(api["2:100"]["inputs"], json!({"text": "hello", "clip": ["1", 1]}));
        assert_eq!(api["3"]["inputs"]["positive"], json!(["2:100", 0]));
        // the same, the instance's value saved by name, and the instance's input list without the setting
        let mut inst = node(
            2,
            "sub-text",
            0,
            &[("clip", "CLIP", Some(10), false)],
            &[("CONDITIONING", "CONDITIONING")],
            json!(["hello"]),
        );
        inst["widgets_values_named"] = json!({"text": "hello"});
        g["nodes"][1] = inst;
        assert_eq!(convert(&g)["2:100"]["inputs"], json!({"text": "hello", "clip": ["1", 1]}));
        // the setting linked from outside: the link wins over the instance's value
        g["nodes"][1] = node(
            2,
            "sub-text",
            0,
            &[("clip", "CLIP", Some(10), false), ("text", "STRING", Some(13), true)],
            &[("CONDITIONING", "CONDITIONING")],
            json!(["hello"]),
        );
        g["nodes"]
            .as_array_mut()
            .unwrap()
            .push(node(5, "PrimitiveString", 0, &[], &[("STRING", "STRING")], json!(["from outside"])));
        g["links"].as_array_mut().unwrap().push(link(13, 5, 0, 2, 1, "STRING"));
        let api = convert(&g);
        assert_eq!(api["2:100"]["inputs"], json!({"text": ["5", 0], "clip": ["1", 1]}));
        // nothing on the instance's input: the inner node keeps its own value
        g["nodes"][1] = node(
            2,
            "sub-text",
            0,
            &[("clip", "CLIP", Some(10), false)],
            &[("CONDITIONING", "CONDITIONING")],
            Value::Null,
        );
        assert_eq!(convert(&g)["2:100"]["inputs"]["text"], json!("inner default"));
        // a muted instance: its inside is not emitted and the sampler loses its input
        g["nodes"][1]["mode"] = json!(2);
        let api = convert(&g);
        assert_eq!(api.as_object().unwrap().keys().collect::<Vec<_>>(), ["1", "3", "5"]);
        assert!(api["3"]["inputs"].get("positive").is_none());
    }

    /// An instance inside a subgraph: ids chain, and links cross both boundaries.
    #[test]
    fn nested_subgraph() {
        let outer = json!({
            "id": "sub-outer", "version": 1, "name": "Outer",
            "inputNode": {"id": -10}, "outputNode": {"id": -20},
            "inputs": [{"id": "i0", "name": "clip", "type": "CLIP", "linkIds": [1]}, {"id": "i1", "name": "text", "type": "STRING", "linkIds": [2]}],
            "outputs": [{"id": "o0", "name": "cond", "type": "CONDITIONING", "linkIds": [3]}],
            "widgets": [],
            "nodes": [node(8, "sub-text", 0, &[("clip", "CLIP", Some(1), false), ("text", "STRING", Some(2), true)], &[("CONDITIONING", "CONDITIONING")], json!(["inner instance"]))],
            "links": [
                {"id": 1, "origin_id": -10, "origin_slot": 0, "target_id": 8, "target_slot": 0, "type": "CLIP"},
                {"id": 2, "origin_id": -10, "origin_slot": 1, "target_id": 8, "target_slot": 1, "type": "STRING"},
                {"id": 3, "origin_id": 8, "origin_slot": 0, "target_id": -20, "target_slot": 0, "type": "CONDITIONING"}
            ],
            "groups": [], "extra": {}
        });
        let mut g = graph(
            vec![
                node(
                    1,
                    "CheckpointLoaderSimple",
                    0,
                    &[],
                    &[("MODEL", "MODEL"), ("CLIP", "CLIP"), ("VAE", "VAE")],
                    json!(["a.safetensors"]),
                ),
                node(
                    7,
                    "sub-outer",
                    0,
                    &[("clip", "CLIP", Some(10), false), ("text", "STRING", None, true)],
                    &[("cond", "CONDITIONING")],
                    json!(["outer value"]),
                ),
                node(
                    3,
                    "KSampler",
                    0,
                    &[("model", "MODEL", Some(11), false), ("positive", "CONDITIONING", Some(12), false)],
                    &[("LATENT", "LATENT")],
                    json!([1, "fixed", 20, 8.0, "euler", "normal", 1.0]),
                ),
            ],
            vec![
                link(10, 1, 1, 7, 0, "CLIP"),
                link(11, 1, 0, 3, 0, "MODEL"),
                link(12, 7, 0, 3, 1, "CONDITIONING"),
            ],
        );
        g["definitions"] = json!({"subgraphs": [text_subgraph(), outer]});
        let api = convert(&g);
        assert_eq!(api.as_object().unwrap().keys().collect::<Vec<_>>(), ["1", "3", "7:8:100"]);
        assert_eq!(api["7:8:100"]["inputs"], json!({"text": "outer value", "clip": ["1", 1]}));
        assert_eq!(api["3"]["inputs"]["positive"], json!(["7:8:100", 0]));
        // a subgraph that contains itself is refused
        g["definitions"]["subgraphs"][1]["nodes"][0]["type"] = json!("sub-outer");
        assert!(ui_to_api(&g, &info()).unwrap_err().contains("“Outer” contains itself"));
    }

    /// A subgraph input of a widget type that only feeds sockets inside is no setting on the
    /// instance: by position, the instance's values belong to the other inputs.
    #[test]
    fn subgraph_input_feeding_a_socket_is_no_setting() {
        let def = json!({
            "id": "sub-switch", "version": 1, "name": "Switch",
            "inputNode": {"id": -10}, "outputNode": {"id": -20},
            "inputs": [{"id": "i0", "name": "a", "type": "STRING", "linkIds": [1]}, {"id": "i1", "name": "flag", "type": "BOOLEAN", "linkIds": [2]}],
            "outputs": [{"id": "o0", "name": "out", "type": "STRING", "linkIds": [3]}],
            "widgets": [],
            "nodes": [node(100, "ComfySwitchNode", 0, &[("switch", "BOOLEAN", Some(2), true), ("on_false", "*", Some(1), false)], &[("out", "STRING")], json!([false]))],
            "links": [
                {"id": 1, "origin_id": -10, "origin_slot": 0, "target_id": 100, "target_slot": 1, "type": "STRING"},
                {"id": 2, "origin_id": -10, "origin_slot": 1, "target_id": 100, "target_slot": 0, "type": "BOOLEAN"},
                {"id": 3, "origin_id": 100, "origin_slot": 0, "target_id": -20, "target_slot": 0, "type": "STRING"}
            ],
            "groups": [], "extra": {}
        });
        let mut g = graph(
            vec![node(
                2,
                "sub-switch",
                0,
                &[("flag", "BOOLEAN", None, true)],
                &[("out", "STRING")],
                json!([true]),
            )],
            vec![],
        );
        g["definitions"] = json!({"subgraphs": [def]});
        let api = convert(&g);
        assert_eq!(api["2:100"]["inputs"], json!({"switch": true}));
        // a value set on the instance for a promoted widget also reaches the sockets it feeds
        g["nodes"][0]["widgets_values_named"] = json!({"a": "literal", "flag": true});
        assert_eq!(convert(&g)["2:100"]["inputs"], json!({"switch": true, "on_false": "literal"}));
    }

    /// A dynamic combo's chosen option brings its sub-settings, written `format.codec.crf`; by
    /// position they follow the combo, by name they are looked up. An option with several
    /// sub-settings cannot be read by position (the server gives their order nowhere).
    #[test]
    fn dynamic_combo_sub_settings() {
        let saver = |w: Value| node(9, "SaveVideo", 0, &[("video", "VIDEO", None, false)], &[("VIDEO", "VIDEO")], w);
        let api = convert(&graph(vec![saver(json!(["clip", "auto", "h264", 20.0]))], vec![]));
        assert_eq!(
            api["9"]["inputs"],
            json!({"filename_prefix": "clip", "format": "auto", "format.codec": "h264", "format.codec.crf": 20.0})
        );
        let mut named = saver(json!(["clip", "auto", "h264", 20.0]));
        named["widgets_values_named"] =
            json!({"filename_prefix": "clip", "format": "auto", "format.codec": "h264", "format.codec.crf": 20.0, "codec": "stale"});
        let api = convert(&graph(vec![named], vec![]));
        assert_eq!(
            api["9"]["inputs"],
            json!({"filename_prefix": "clip", "format": "auto", "format.codec": "h264", "format.codec.crf": 20.0})
        );
        // another option: no sub-settings
        let api = convert(&graph(vec![saver(json!(["clip", "mp4"]))], vec![]));
        assert_eq!(api["9"]["inputs"], json!({"filename_prefix": "clip", "format": "mp4"}));
        // a choice the server does not offer, by position: refused
        let e = ui_to_api(&graph(vec![saver(json!(["clip", "avi"]))], vec![]), &info()).unwrap_err();
        assert!(e.contains("“avi” is not a choice the ComfyUI server offers for format"), "{e}");
        // two sub-settings under one option, by position: refused with the way out
        let adv = |w: Value, named: Option<Value>| {
            let mut n = node(8, "SaveImageAdvanced", 0, &[("images", "IMAGE", None, false)], &[("IMAGE", "IMAGE")], w);
            if let Some(nm) = named {
                n["widgets_values_named"] = nm;
            }
            n
        };
        let e = ui_to_api(&graph(vec![adv(json!(["png", "16-bit", "sRGB"]), None)], vec![]), &info()).unwrap_err();
        assert!(
            e.contains("Node 8 (SaveImageAdvanced") && e.contains("settings under “format”") && e.contains("save it again"),
            "{e}"
        );
        let api = convert(&graph(
            vec![adv(
                json!(["png", "16-bit", "sRGB"]),
                Some(json!({"format": "png", "format.bit_depth": "16-bit", "format.input_color_space": "sRGB"})),
            )],
            vec![],
        ));
        assert_eq!(
            api["8"]["inputs"],
            json!({"format": "png", "format.bit_depth": "16-bit", "format.input_color_space": "sRGB"})
        );
    }

    /// A comma-joined type with a `widgetType` is a widget; `forceInput` makes a socket; the
    /// match-type sockets of a switch take no entry.
    #[test]
    fn widget_type_and_force_input() {
        let g = graph(
            vec![
                node(1, "LTXVEmptyLatentAudio", 0, &[], &[("LATENT", "LATENT")], json!([121, 25, 1])),
                node(
                    2,
                    "TextGenerate",
                    0,
                    &[("system_prompt", "STRING", None, false)],
                    &[("STRING", "STRING")],
                    json!(["describe"]),
                ),
                node(
                    3,
                    "ComfySwitchNode",
                    0,
                    &[("on_false", "*", Some(10), false), ("on_true", "*", None, false)],
                    &[("out", "*")],
                    json!([true]),
                ),
            ],
            vec![link(10, 2, 0, 3, 0, "STRING")],
        );
        let api = convert(&g);
        assert_eq!(api["1"]["inputs"], json!({"frames_number": 121, "frame_rate": 25, "batch_size": 1}));
        assert_eq!(api["2"]["inputs"], json!({"prompt": "describe"}));
        assert_eq!(api["3"]["inputs"], json!({"switch": true, "on_false": ["2", 0]}));
    }

    /// A class the server lacks is named, with the node; every problem in one message.
    #[test]
    fn unknown_class_is_reported() {
        let mut n = node(1, "MyCustomNode", 0, &[], &[], Value::Null);
        n["title"] = json!("Custom");
        let g = graph(vec![n, node(2, "OtherNode", 0, &[], &[], Value::Null)], vec![]);
        let e = ui_to_api(&g, &info()).unwrap_err();
        assert!(
            e.contains("The ComfyUI server has no node “MyCustomNode” (node 1, “Custom”)") && e.contains("“OtherNode” (node 2"),
            "{e}"
        );
    }

    /// Every `*.json` of `GEAR_TEST_UI_GRAPHS` against `GEAR_TEST_OBJECT_INFO` (skipped when
    /// unset): converts, and checks that nothing of the canvas remains, that every link points at
    /// a node of the result and at an output it has, that every required socket is linked and
    /// every required setting has a value. `GEAR_TEST_UI_GRAPHS_OUT` keeps the results.
    #[test]
    fn official_graphs() {
        let (Ok(dir), Ok(info_path)) = (std::env::var("GEAR_TEST_UI_GRAPHS"), std::env::var("GEAR_TEST_OBJECT_INFO")) else {
            return;
        };
        let info: Value = serde_json::from_str(&std::fs::read_to_string(&info_path).unwrap()).unwrap();
        let out_dir = std::env::var("GEAR_TEST_UI_GRAPHS_OUT").ok();
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        files.sort();
        assert!(!files.is_empty(), "no *.json in {dir}");
        for path in files {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let ui: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert!(is_ui_format(&ui) && !is_api_format(&ui), "{name}: not the UI format");
            let api = ui_to_api(&ui, &info).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(is_api_format(&api), "{name}: the result is not the API format");
            let nodes = api.as_object().unwrap();
            let mut problems = Vec::new();
            for (id, n) in nodes {
                let class = n["class_type"].as_str().unwrap();
                assert!(!VIRTUAL.contains(&class), "{name}: {id} is a {class}");
                let Some(spec) = info.get(class) else {
                    problems.push(format!("{id}: class {class} is unknown to the server (a subgraph instance left over?)"));
                    continue;
                };
                for (field, v) in n["inputs"].as_object().unwrap() {
                    let Some(l) = v.as_array() else { continue };
                    let (Some(to), Some(slot)) = (l.first().and_then(Value::as_str), l.get(1).and_then(Value::as_u64)) else {
                        problems.push(format!("{id}.{field}: malformed link {v}"));
                        continue;
                    };
                    match nodes.get(to) {
                        None => problems.push(format!("{id}.{field} links to {to}, which is not in the result")),
                        Some(t) => {
                            let outs = info[t["class_type"].as_str().unwrap()]["output"].as_array().map_or(0, Vec::len);
                            if slot as usize >= outs {
                                problems.push(format!("{id}.{field} links to output {slot} of {to}, which has {outs}"));
                            }
                        }
                    }
                }
                for (field, s) in ordered(&spec["input"], spec.get("input_order"), "required") {
                    let present = n["inputs"].get(field);
                    match widget_kind(s) {
                        None if !present.is_some_and(Value::is_array) => {
                            problems.push(format!("{id} ({class}): required input {field} is not linked"))
                        }
                        Some(Kind::Plain | Kind::Combo | Kind::Dynamic) if present.is_none() => {
                            problems.push(format!("{id} ({class}): required setting {field} has no value"))
                        }
                        _ => {}
                    }
                }
            }
            assert!(problems.is_empty(), "{name}:\n{}", problems.join("\n"));
            println!("{name}: {} nodes", nodes.len());
            if let Some(out) = &out_dir {
                std::fs::create_dir_all(out).unwrap();
                std::fs::write(std::path::Path::new(out).join(&name), serde_json::to_string_pretty(&api).unwrap()).unwrap();
            }
        }
    }
}
