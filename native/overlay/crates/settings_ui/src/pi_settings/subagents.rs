use super::*;

pub(super) struct RoleForm {
    value: Value,
    name: Entity<Editor>,
    description: Entity<Editor>,
    instructions: Entity<Editor>,
    extra_tools: Entity<Editor>,
    confirm: bool,
}

fn choices(values: &[&str]) -> Vec<(String, String)> {
    values.iter().map(|s| (s.to_lowercase(), s.to_string())).collect()
}

impl PiSettingsView {
    fn edit_role(&mut self, mut value: Value, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tools) = value["tools"].as_array_mut()
            && tools.iter().any(|t| t == "read")
        {
            tools.retain(|t| t != "read");
            for name in ["tool:read", "find", "grep", "ls"] {
                if !tools.iter().any(|t| t == name) { tools.push(json!(name)); }
            }
        }
        let name = input("lowercase-role-name", false, window, cx);
        let description = input("When should the main agent use this role?", false, window, cx);
        let instructions = cx.new(|cx| Editor::auto_height(5, 16, window, cx));
        let extra_tools = input("tool:plugin_tool, mcp:server", false, window, cx);
        let extra = value["tools"].as_array().into_iter().flatten().filter_map(Value::as_str)
            .filter(|s| *s != "tool:read" && s.contains(':')).collect::<Vec<_>>().join(", ");
        description.update(cx, |e, cx| e.set_text(value["description"].as_str().unwrap_or_default().to_owned(), window, cx));
        instructions.update(cx, |e, cx| e.set_text(value["systemPrompt"].as_str().unwrap_or_default().to_owned(), window, cx));
        extra_tools.update(cx, |e, cx| e.set_text(extra, window, cx));
        self.role = Some(RoleForm {value, name, description, instructions, extra_tools, confirm:false});
        self.notice.clear();
        self.scroll_handle.set_offset(Default::default());
        cx.notify();
    }

    fn role_levels(&self, model: &str) -> Vec<String> {
        for provider in self.providers() {
            let id = provider["id"].as_str().unwrap_or_default();
            for item in provider["models"].as_array().into_iter().flatten() {
                let name = item["id"].as_str().unwrap_or_default();
                if name == model || format!("{id}/{name}") == model {
                    return item["thinkingLevels"].as_array().into_iter().flatten()
                        .filter_map(Value::as_str).map(str::to_owned).collect();
                }
            }
        }
        ["off", "minimal", "low", "medium", "high", "xhigh"].map(str::to_owned).to_vec()
    }

    pub(super) fn select_delegation(&mut self, id: &str, choice: &str, window: &mut Window, cx: &mut Context<Self>) {
        let key = id.trim_start_matches("delegation-");
        let Some(data) = &self.data else { return };
        let mut value = self.role.as_ref().map(|f| f.value.clone()).unwrap_or_else(|| data["subagents"]["policy"].clone());
        let Some(fields) = value.as_object_mut() else { return };
        if choice.is_empty() {
            fields.remove(key);
        } else if key == "parallel" {
            let Ok(n) = choice.parse::<u8>() else { return };
            fields.insert(key.into(), json!(n));
        } else {
            fields.insert(key.into(), json!(choice));
        }
        let effective = if self.role.is_some() && choice.is_empty() {
            data["subagents"]["policy"]["model"].as_str().unwrap_or_default()
        } else { choice };
        if key == "model" && fields.get("thinking").and_then(Value::as_str)
            .is_some_and(|level| !self.role_levels(effective).iter().any(|s| s == level)) {
            fields.remove("thinking");
        }
        if let Some(form) = &mut self.role {
            form.value = value;
            form.confirm = false;
        } else {
            self.request(json!({"operation":"subagent-policy", "expected":value["revision"], "value":value}), window, cx);
        }
    }

    fn role_model(&self, value: &Value, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let model = value["model"].as_str()
            .or_else(|| self.data.as_ref()?.get("subagents")?["policy"]["model"].as_str())
            .unwrap_or_default();
        let inherit = if self.role.is_some() { "Inherit defaults" } else { "Inherit parent" };
        let mut models = vec![(String::new(), inherit.to_owned())];
        models.extend(self.enabled_refs().into_iter().map(|s| (s.clone(), s)));
        let mut levels = vec![(String::new(), inherit.to_owned())];
        levels.extend(self.role_levels(model).into_iter().map(|s| (s.clone(), s)));
        v_flex().gap_2()
            .child(field("Model", self.selector("delegation-model", value["model"].as_str().unwrap_or(inherit).into(), models, window, cx)))
            .child(field("Thinking", self.selector("delegation-thinking", value["thinking"].as_str().unwrap_or(inherit).into(), levels, window, cx)))
            .into_any_element()
    }

    fn save_role(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.role else { return };
        let mut value = form.value.clone();
        let create = value["name"].is_null();
        if create { value["name"] = json!(form.name.read(cx).text(cx).trim()); }
        value["description"] = json!(form.description.read(cx).text(cx).trim());
        value["systemPrompt"] = json!(form.instructions.read(cx).text(cx));
        let Some(tools) = value["tools"].as_array_mut() else { return };
        if !tools.iter().any(|t| t == "inherit") {
            tools.retain(|t| t == "tool:read" || !t.as_str().is_some_and(|s| s.contains(':')));
            tools.extend(form.extra_tools.read(cx).text(cx).split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| json!(s)));
        }
        self.request(json!({"operation":"subagent-save", "value":value, "create":create, "expected":value["revision"]}), window, cx);
    }

    fn role_form(&self, form: &RoleForm, categories: &Value, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let value = &form.value;
        let inherit = value["tools"].as_array().is_some_and(|list| list.iter().any(|v| v == "inherit"));
        let mut tools = h_flex().gap_3().flex_wrap();
        for tool in categories.as_array().into_iter().flatten().filter_map(Value::as_str) {
            if inherit && tool != "inherit" { continue; }
            let label = match tool {
                "inherit" => "Inherit parent tools",
                "tool:read" => "read",
                _ => tool,
            };
            let selected = value["tools"].as_array().is_some_and(|list| list.iter().any(|v| v == tool));
            let name = tool.to_owned();
            let weak = cx.weak_entity();
            tools = tools.child(Checkbox::new(SharedString::from(format!("role-tool-{tool}")), selected.into())
                .label(label.to_owned()).disabled(self.busy).on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |view, cx| {
                        if let Some(list) = view.role.as_mut().and_then(|f| f.value["tools"].as_array_mut()) {
                            if name == "inherit" {
                                list.clear();
                                if !selected { list.push(json!("inherit")); }
                            } else if selected {
                                list.retain(|s| s != name.as_str());
                            } else {
                                list.push(json!(name));
                            }
                            cx.notify();
                        }
                    });
                }));
        }
        let mut page = v_flex().gap_3();
        page = if let Some(name) = value["name"].as_str() {
            page.child(Label::new(format!("Edit {name}")).size(LabelSize::Large))
        } else { page.child(field("New role name", text_field(form.name.clone(), cx))) };
        let mut buttons = h_flex().gap_2()
            .child(Button::new("role-save", "Save").style(ButtonStyle::Filled).disabled(self.busy)
                .on_click(cx.listener(|view, _, window, cx| view.save_role(window, cx))))
            .child(Button::new("role-cancel", "Cancel").disabled(self.busy).on_click(cx.listener(|view, _, _, cx| {
                view.role = None;
                view.notice.clear();
                cx.notify();
            })));
        if !value["revision"].is_null() {
            let action = if value["builtin"] == true { "Reset" } else { "Delete" };
            let label = if form.confirm { format!("Confirm {action}") } else { action.into() };
            buttons = buttons.child(div().flex_1()).child(Button::new("role-remove", label).disabled(self.busy)
                .on_click(cx.listener(|view, _, window, cx| {
                    let Some(form) = &mut view.role else { return };
                    if !form.confirm { form.confirm = true; cx.notify(); return; }
                    let request = json!({"operation":"subagent-remove", "name":form.value["name"], "expected":form.value["revision"]});
                    view.request(request, window, cx);
                })));
        }
        page.child(field("Description", text_field(form.description.clone(), cx)))
            .child(self.role_model(value, window, cx))
            .child(field("Allowed tools", tools))
            .when(!inherit, |page| page.child(field("Additional tools or MCP servers", text_field(form.extra_tools.clone(), cx))))
            .child(field("Instructions", text_field(form.instructions.clone(), cx)))
            .child(buttons).into_any_element()
    }

    pub(super) fn subagents_page(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(data) = &self.data else { return Label::new("Loading subagents…").into_any_element() };
        let agents = &data["subagents"];
        if let Some(form) = &self.role { return self.role_form(form, &agents["tools"], window, cx); }
        let config = &agents["policy"];
        let Some(strategy) = config["strategy"].as_str() else { return Label::new("Update agent.exe to manage subagents.").into_any_element() };
        let modes = choices(&["Off", "Manual", "Auto", "Proactive"]);
        let label = modes.iter().find(|(id, _)| id == strategy).map(|(_, label)| label.clone()).unwrap_or_default();
        let hint = match strategy {
            "off" => "Delegation is disabled.",
            "manual" => "Ask the model to delegate only on explicit request.",
            "proactive" => "Encourage parallel work and independent review for nontrivial tasks. May cost more.",
            _ => "Suggest delegation when it saves time or context. The model decides.",
        };
        let mut page = v_flex().gap_3()
            .when(config["invalid"] == true, |page| page.child(Label::new("Invalid subagents.json. Saving a setting will replace it.").color(Color::Error)))
            .child(field("Delegation strategy", self.selector("delegation-strategy", label, modes, window, cx)))
            .child(Label::new(hint).size(LabelSize::Small).color(Color::Muted))
            .child(self.role_model(config, window, cx))
            .child(field("Parallel agents per batch", self.selector("delegation-parallel", config["parallel"].to_string(), choices(&["1","2","3","4"]), window, cx)))
            .child(h_flex().gap_2().pt_3().child(Label::new("Roles").size(LabelSize::Large)).child(div().flex_1())
                .child(Button::new("roles-refresh", "Refresh").disabled(self.busy).on_click(cx.listener(|view, _, window, cx| view.request(json!({"operation":"status"}), window, cx))))
                .child(Button::new("role-new", "Add role").style(ButtonStyle::Outlined).disabled(self.busy)
                    .on_click(cx.listener(|view, _, window, cx| view.edit_role(json!({"tools":["tool:read"]}), window, cx)))));
        for error in agents["errors"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            page = page.child(Label::new(error.to_owned()).color(Color::Error));
        }
        for role in agents["roles"].as_array().into_iter().flatten() {
            let Some(name) = role["name"].as_str() else { continue };
            let edit = role.clone();
            let toggle = role.clone();
            let weak = cx.weak_entity();
            let model = role["model"].as_str().unwrap_or("Inherit");
            let thinking = role["thinking"].as_str().unwrap_or("Inherit");
            page = page.child(v_flex().gap_1().pt_2().border_t_1().border_color(cx.theme().colors().border_variant)
                .child(h_flex().gap_2().child(Label::new(name.to_owned())).child(div().flex_1())
                    .child(Button::new(SharedString::from(format!("role-edit-{name}")), "Edit").disabled(self.busy)
                        .on_click(cx.listener(move |view, _, window, cx| view.edit_role(edit.clone(), window, cx))))
                    .child(Switch::new(SharedString::from(format!("role-enable-{name}")), (role["enabled"] != false).into())
                        .aria_label(format!("Enable {name}")).disabled(self.busy).on_click(move |state, window, cx| {
                            let mut value = toggle.clone();
                            value["enabled"] = json!(*state == ToggleState::Selected);
                            let _ = weak.update(cx, |view, cx| view.request(json!({"operation":"subagent-save", "expected":value["revision"], "value":value}), window, cx));
                        })))
                .child(Label::new(role["description"].as_str().unwrap_or_default().to_owned()).size(LabelSize::Small).color(Color::Muted))
                .child(Label::new(format!("Model: {model}  ·  Thinking: {thinking}")).size(LabelSize::Small)));
        }
        page.into_any_element()
    }
}
