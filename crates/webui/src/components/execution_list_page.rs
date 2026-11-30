use crate::{
    app::{AppState, Route},
    components::{
        execution_status::{ExecutionStatus, StatusCacheContext, StatusState, extract_status},
        ffqn_with_links::FfqnWithLinks,
        notification::{Notification, NotificationContext},
        pagination::page_link,
        time_display::{TimeDisplayControl, TimeMode, Timestamp},
    },
    model::ComponentConfigExt,
    model::{ComponentTypeExt as _, ExecutionIdExt as _},
    rest,
    util::time::{TimeGranularity, human_formatted_timedelta},
};
use concepts::{FunctionFqn, IfcFqnName, component_id::ComponentType, storage::PendingState};
use gloo::timers::callback::Timeout;
use hashbrown::{HashMap, HashSet};
use jiff::Timestamp as JiffTimestamp;
use log::{debug, error};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Deref,
    str::FromStr,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlInputElement;
use yew::prelude::*;
use yew_router::prelude::*;

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct ExecutionQuery {
    /// If true, shows child executions. (Maps to !top_level_only)
    #[serde(default)]
    pub show_derived: bool,
    #[serde(default)]
    pub show_details: bool,
    /// Webhook executions are hidden unless set, or unless the filter targets specific
    /// executions (ID prefix, function or component).
    #[serde(default)]
    pub show_webhooks: bool,
    pub upgrade: Option<UpgradeFilter>,
    pub execution_id_prefix: Option<String>,
    pub ffqn_prefix: Option<String>,
    pub component_digest: Option<String>,
    pub deployment_id: Option<String>,
    #[serde(default)]
    pub status: Option<StatusFilterList>,
    /// Opaque cursor returned by the server.
    pub cursor: Option<String>,
    pub direction: Option<Direction>,
    #[serde(default)]
    pub include_cursor: bool,
}

/// Unfinished executions left behind by a redeploy, relative to the active deployment.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeFilter {
    /// Component digest is not part of the active deployment.
    Outdated,
    /// Auto-upgrade to the active deployment failed.
    UpgradeFailed,
}

impl UpgradeFilter {
    fn as_str(self) -> &'static str {
        match self {
            UpgradeFilter::Outdated => "outdated",
            UpgradeFilter::UpgradeFailed => "upgrade_failed",
        }
    }
}

impl ExecutionQuery {
    /// Webhooks are hidden only when the filter does not already target specific executions.
    fn hides_webhooks(&self) -> bool {
        !self.show_webhooks
            && self.execution_id_prefix.is_none()
            && self.ffqn_prefix.is_none()
            && self.component_digest.is_none()
    }
}

/// Execution state filter, using the same buckets as the deployment summary.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StatusFilter {
    Locked,
    Pending,
    Scheduled,
    Blocked,
    Paused,
    Cancelling,
    Finished,
    FinishedOk,
    FinishedError,
    FinishedExecutionFailure,
}

/// Comma-separated list of [`StatusFilter`]s, matched with OR semantics.
/// Encoded in the URL as e.g. `status=locked,pending,blocked`.
#[derive(Clone, Debug, PartialEq, serde_with::SerializeDisplay, serde_with::DeserializeFromStr)]
pub struct StatusFilterList(pub Vec<StatusFilter>);

impl StatusFilterList {
    /// Locked, pending or blocked: executions that will progress on their own.
    pub fn in_progress() -> StatusFilterList {
        StatusFilterList(vec![
            StatusFilter::Locked,
            StatusFilter::Pending,
            StatusFilter::Blocked,
        ])
    }

    /// Every state except finished.
    pub fn unfinished() -> StatusFilterList {
        StatusFilterList(vec![
            StatusFilter::Locked,
            StatusFilter::Pending,
            StatusFilter::Scheduled,
            StatusFilter::Blocked,
            StatusFilter::Paused,
            StatusFilter::Cancelling,
        ])
    }

    pub fn single(status: StatusFilter) -> StatusFilterList {
        StatusFilterList(vec![status])
    }
}

impl std::fmt::Display for StatusFilterList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut first = true;
        for status in &self.0 {
            if !first {
                write!(f, ",")?;
            }
            first = false;
            write!(f, "{}", status.as_str())?;
        }
        Ok(())
    }
}

impl FromStr for StatusFilterList {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let filters = s
            .split(',')
            .map(StatusFilter::from_value)
            .collect::<Option<Vec<_>>>()
            .filter(|filters| !filters.is_empty())
            .ok_or_else(|| format!("invalid status filter list: `{s}`"))?;
        Ok(StatusFilterList(filters))
    }
}

impl StatusFilter {
    pub const ALL: [StatusFilter; 10] = [
        StatusFilter::Locked,
        StatusFilter::Pending,
        StatusFilter::Scheduled,
        StatusFilter::Blocked,
        StatusFilter::Paused,
        StatusFilter::Cancelling,
        StatusFilter::Finished,
        StatusFilter::FinishedOk,
        StatusFilter::FinishedError,
        StatusFilter::FinishedExecutionFailure,
    ];

    fn as_str(self) -> &'static str {
        match self {
            StatusFilter::Locked => "locked",
            StatusFilter::Pending => "pending",
            StatusFilter::Scheduled => "scheduled",
            StatusFilter::Blocked => "blocked",
            StatusFilter::Paused => "paused",
            StatusFilter::Cancelling => "cancelling",
            StatusFilter::Finished => "finished",
            StatusFilter::FinishedOk => "finished_ok",
            StatusFilter::FinishedError => "finished_error",
            StatusFilter::FinishedExecutionFailure => "finished_execution_failure",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            StatusFilter::Locked => "Locked",
            StatusFilter::Pending => "Pending",
            StatusFilter::Scheduled => "Scheduled",
            StatusFilter::Blocked => "Blocked",
            StatusFilter::Paused => "Paused",
            StatusFilter::Cancelling => "Cancelling",
            StatusFilter::Finished => "Finished (any)",
            StatusFilter::FinishedOk => "Finished OK",
            StatusFilter::FinishedError => "Finished with error",
            StatusFilter::FinishedExecutionFailure => "Execution failed",
        }
    }

    fn from_value(value: &str) -> Option<StatusFilter> {
        StatusFilter::ALL
            .into_iter()
            .find(|status| status.as_str() == value)
    }
}
impl ExecutionQuery {
    fn flip(mut self, old_direction: Direction) -> ExecutionQuery {
        self.direction = Some(old_direction.flip());
        self.include_cursor = !self.include_cursor;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Default)]
pub enum Direction {
    #[default]
    Older,
    Newer,
}
impl Direction {
    fn flip(&self) -> Direction {
        match self {
            Direction::Older => Direction::Newer,
            Direction::Newer => Direction::Older,
        }
    }
}

fn execution_function_filter(value: String) -> (&'static str, String) {
    let scope = if value
        .rsplit_once('.')
        .is_some_and(|(left, _)| left.contains('/'))
    {
        "function"
    } else if value.contains('/') {
        "interface"
    } else {
        "package"
    };
    (scope, value)
}

#[derive(Clone, PartialEq)]
struct FunctionPrefixPickerData {
    packages: Vec<String>,
    interfaces_by_package: BTreeMap<String, Vec<String>>,
    functions_by_interface: BTreeMap<String, Vec<String>>,
}

/// Mirrors the server's `cron_ffqn`: the FFQN of a cron's tracker executions.
fn cron_ffqn(target: &FunctionFqn) -> FunctionFqn {
    FunctionFqn {
        ifc_fqn: IfcFqnName::new_arc(format!("obelisk-cron-{}", target.ifc_fqn).into()),
        function_name: target.function_name.clone(),
    }
}

fn build_function_prefix_picker_data(app_state: &AppState) -> FunctionPrefixPickerData {
    let mut packages = HashSet::new();
    let mut interfaces_by_package: HashMap<String, HashSet<String>> = HashMap::new();
    let mut functions_by_interface: HashMap<String, HashSet<String>> = HashMap::new();

    let exported = app_state
        .ffqns_to_details
        .keys()
        .filter(|ffqn| !ffqn.ifc_fqn.is_extension())
        .cloned();
    // Cron tracker executions run under `obelisk-cron-<target>`; the server lists a cron's target as its import.
    let crons = app_state
        .components_by_id
        .values()
        .filter(|component| component.component_type() == ComponentType::Cron)
        .flat_map(|component| component.imported_fns())
        .map(|import| cron_ffqn(&import.ffqn));
    for ffqn in exported.chain(crons) {
        let package = ffqn.ifc_fqn.pkg_fqn_name().to_string();
        let interface = ffqn.ifc_fqn.to_string();
        let function = ffqn.to_string();

        packages.insert(package.clone());
        interfaces_by_package
            .entry(package)
            .or_default()
            .insert(interface.clone());
        functions_by_interface
            .entry(interface)
            .or_default()
            .insert(function);
    }

    let mut packages = packages.into_iter().collect::<Vec<_>>();
    packages.sort();

    let interfaces_by_package = interfaces_by_package
        .into_iter()
        .map(|(package, interfaces)| {
            let mut interfaces = interfaces.into_iter().collect::<Vec<_>>();
            interfaces.sort();
            (package, interfaces)
        })
        .collect::<BTreeMap<_, _>>();

    let functions_by_interface = functions_by_interface
        .into_iter()
        .map(|(interface, functions)| {
            let mut functions = functions.into_iter().collect::<Vec<_>>();
            functions.sort();
            (interface, functions)
        })
        .collect::<BTreeMap<_, _>>();

    FunctionPrefixPickerData {
        packages,
        interfaces_by_package,
        functions_by_interface,
    }
}

#[derive(Properties, PartialEq)]
struct FunctionPrefixInputProps {
    pub value: String,
    pub on_apply: Callback<Option<String>>,
}

#[function_component(FunctionPrefixInput)]
fn function_prefix_input(props: &FunctionPrefixInputProps) -> Html {
    let app_state =
        use_context::<AppState>().expect("AppState context is set when starting the App");
    let picker_data = build_function_prefix_picker_data(&app_state);

    let is_modal_open = use_state(|| false);
    let draft_value = use_state(|| props.value.clone());
    let selected_package = use_state(|| None::<String>);
    let selected_interface = use_state(|| None::<String>);

    {
        let draft_value = draft_value.clone();
        let selected_package = selected_package.clone();
        let selected_interface = selected_interface.clone();
        let value = props.value.clone();
        let picker_data = picker_data.clone();
        use_effect_with(props.value.clone(), move |_| {
            draft_value.set(value.clone());

            let package_match = picker_data
                .packages
                .iter()
                .find(|package| *package == &value)
                .cloned();
            let interface_match =
                picker_data
                    .interfaces_by_package
                    .iter()
                    .find_map(|(package, interfaces)| {
                        interfaces
                            .iter()
                            .find(|interface| *interface == &value)
                            .map(|interface| (package.clone(), interface.clone()))
                    });
            let function_match =
                picker_data
                    .functions_by_interface
                    .iter()
                    .find_map(|(interface, functions)| {
                        functions
                            .iter()
                            .find(|function| *function == &value)
                            .map(|_| interface.clone())
                    });

            if let Some(package) = package_match {
                selected_package.set(Some(package));
                selected_interface.set(None);
            } else if let Some((package, interface)) = interface_match {
                selected_package.set(Some(package));
                selected_interface.set(Some(interface));
            } else if let Some(interface) = function_match {
                let package =
                    picker_data
                        .interfaces_by_package
                        .iter()
                        .find_map(|(package, interfaces)| {
                            interfaces
                                .iter()
                                .find(|candidate| *candidate == &interface)
                                .map(|_| package.clone())
                        });
                selected_package.set(package);
                selected_interface.set(Some(interface));
            } else {
                selected_package.set(None);
                selected_interface.set(None);
            }

            || ()
        });
    }

    let open_modal_on_focus = {
        let is_modal_open = is_modal_open.clone();
        Callback::from(move |_: FocusEvent| is_modal_open.set(true))
    };
    let open_modal_on_click = {
        let is_modal_open = is_modal_open.clone();
        Callback::from(move |_: MouseEvent| is_modal_open.set(true))
    };
    let close_modal = {
        let is_modal_open = is_modal_open.clone();
        Callback::from(move |_| is_modal_open.set(false))
    };
    let close_modal_on_click = {
        let close_modal = close_modal.clone();
        Callback::from(move |_: MouseEvent| close_modal.emit(()))
    };
    let on_draft_input = {
        let draft_value = draft_value.clone();
        Callback::from(move |e: InputEvent| {
            let input: HtmlInputElement = e.target_unchecked_into();
            draft_value.set(input.value());
        })
    };
    let on_clear = {
        let draft_value = draft_value.clone();
        let selected_package = selected_package.clone();
        let selected_interface = selected_interface.clone();
        let on_apply = props.on_apply.clone();
        let is_modal_open = is_modal_open.clone();
        Callback::from(move |_| {
            draft_value.set(String::new());
            selected_package.set(None);
            selected_interface.set(None);
            on_apply.emit(None);
            is_modal_open.set(false);
        })
    };
    let on_apply = {
        let draft_value = draft_value.clone();
        let on_apply = props.on_apply.clone();
        let is_modal_open = is_modal_open.clone();
        Callback::from(move |_| {
            let value = (*draft_value).clone();
            on_apply.emit((!value.is_empty()).then_some(value));
            is_modal_open.set(false);
        })
    };

    {
        let close_modal = close_modal.clone();
        let is_modal_open = *is_modal_open;
        use_effect_with(is_modal_open, move |is_open| {
            let listener = if *is_open {
                let closure = Closure::<dyn Fn(web_sys::KeyboardEvent)>::new(
                    move |e: web_sys::KeyboardEvent| {
                        if e.key() == "Escape" {
                            close_modal.emit(());
                        }
                    },
                );
                let window = web_sys::window().expect("window should exist");
                window
                    .add_event_listener_with_callback("keydown", closure.as_ref().unchecked_ref())
                    .expect("failed to add keydown listener");
                Some((window, closure))
            } else {
                None
            };

            move || {
                if let Some((window, closure)) = listener {
                    window
                        .remove_event_listener_with_callback(
                            "keydown",
                            closure.as_ref().unchecked_ref(),
                        )
                        .expect("failed to remove keydown listener");
                }
            }
        });
    }
    let selected_package_value = (*selected_package).clone();
    let selected_interface_value = (*selected_interface).clone();
    let interfaces = selected_package_value
        .as_ref()
        .and_then(|package| picker_data.interfaces_by_package.get(package))
        .cloned()
        .unwrap_or_default();
    let functions = selected_interface_value
        .as_ref()
        .and_then(|interface| picker_data.functions_by_interface.get(interface))
        .cloned()
        .unwrap_or_default();

    html! {
        <>
            <input
                type="text"
                class="function-prefix-trigger"
                placeholder="Package, Interface, or Function..."
                readonly=true
                value={props.value.clone()}
                onfocus={open_modal_on_focus}
                onclick={open_modal_on_click}
            />

            if *is_modal_open {
                <div class="modal-overlay" onclick={close_modal_on_click.clone()}>
                    <div
                        class="modal-window function-prefix-modal-window"
                        onclick={Callback::from(|e: MouseEvent| e.stop_propagation())}
                    >
                        <div class="modal-header">
                            <h3>{"Function Filter"}</h3>
                            <button class="modal-dismiss" type="button" onclick={close_modal_on_click}>
                                {"×"}
                            </button>
                        </div>

                        <div class="function-prefix-modal-body">
                            <div class="function-prefix-modal-manual">
                                <label for="function-prefix-manual">{"Manual filter"}</label>
                                <input
                                    id="function-prefix-manual"
                                    type="text"
                                    value={(*draft_value).clone()}
                                    oninput={on_draft_input}
                                    placeholder="namespace:package[@version], namespace:package/interface[@version], or namespace:package/interface[@version].function"
                                />
                            </div>

                            <div class="function-prefix-modal-columns">
                                <div class="function-prefix-modal-column">
                                    <div class="function-prefix-modal-column-title">{"Packages"}</div>
                                    <div class="function-prefix-modal-list">
                                        {for picker_data.packages.iter().map(|package| {
                                            let package_value = package.clone();
                                            let selected_package = selected_package.clone();
                                            let selected_interface = selected_interface.clone();
                                            let draft_value = draft_value.clone();
                                            let is_selected = selected_package_value.as_ref() == Some(package)
                                                && selected_interface_value.is_none()
                                                && *draft_value == *package;
                                            let onclick = Callback::from(move |_| {
                                                selected_package.set(Some(package_value.clone()));
                                                selected_interface.set(None);
                                                draft_value.set(package_value.clone());
                                            });
                                            html! {
                                                <button
                                                    type="button"
                                                    class={classes!("function-prefix-option", is_selected.then_some("selected"))}
                                                    {onclick}
                                                >
                                                    {package}
                                                </button>
                                            }
                                        })}
                                    </div>
                                </div>

                                <div class="function-prefix-modal-column">
                                    <div class="function-prefix-modal-column-title">{"Interfaces"}</div>
                                    <div class="function-prefix-modal-list">
                                        {for interfaces.iter().map(|interface| {
                                            let interface_value = interface.clone();
                                            let selected_interface = selected_interface.clone();
                                            let draft_value = draft_value.clone();
                                            let is_selected = selected_interface_value.as_ref() == Some(interface)
                                                && *draft_value == *interface;
                                            let onclick = Callback::from(move |_| {
                                                selected_interface.set(Some(interface_value.clone()));
                                                draft_value.set(interface_value.clone());
                                            });
                                            html! {
                                                <button
                                                    type="button"
                                                    class={classes!("function-prefix-option", is_selected.then_some("selected"))}
                                                    {onclick}
                                                >
                                                    {interface}
                                                </button>
                                            }
                                        })}
                                    </div>
                                </div>

                                <div class="function-prefix-modal-column">
                                    <div class="function-prefix-modal-column-title">{"Functions"}</div>
                                    <div class="function-prefix-modal-list">
                                        {for functions.iter().map(|function| {
                                            let function_value = function.clone();
                                            let draft_value = draft_value.clone();
                                            let function_name = FunctionFqn::from_str(function)
                                                .map(|ffqn| ffqn.function_name.to_string())
                                                .unwrap_or_else(|_| function.clone());
                                            let is_selected = *draft_value == *function;
                                            let onclick = Callback::from(move |_| {
                                                draft_value.set(function_value.clone());
                                            });
                                            html! {
                                                <button
                                                    type="button"
                                                    class={classes!("function-prefix-option", is_selected.then_some("selected"))}
                                                    {onclick}
                                                >
                                                    {function_name}
                                                </button>
                                            }
                                        })}
                                    </div>
                                </div>
                            </div>
                        </div>

                        <div class="modal-footer">
                            <button type="button" onclick={on_clear}>{"Clear"}</button>
                            <button type="button" onclick={on_apply}>{"Apply Filter"}</button>
                        </div>
                    </div>
                </div>
            }
        </>
    }
}

#[component(ExecutionListPage)]
pub fn execution_list_page() -> Html {
    let app_state =
        use_context::<AppState>().expect("AppState context is set when starting the App");
    let notifications =
        use_context::<NotificationContext>().expect("NotificationContext should be provided");

    let location = use_location().expect("should be called inside a router");
    let navigator = use_navigator().expect("should be called inside a router");

    // Deserialize query from URL or use default
    let query = location.query::<ExecutionQuery>().unwrap_or_default();

    // State to hold the API response
    let response_state = use_state(|| None);

    // Cache status to persist across pagination/refresh
    let status_cache = use_reducer_eq(StatusState::default);

    let prefix_ref = use_node_ref();
    let deployment_id_ref = use_node_ref();
    let component_digest_ref = use_node_ref();
    let ffqn_prefix_state = use_state(|| query.ffqn_prefix.clone().unwrap_or_default());

    let selected_executions = use_state(BTreeSet::<String>::new);
    let delete_force_non_terminal = use_state(|| false);
    let delete_armed = use_state(|| false);
    let delete_in_flight = use_state(|| false);
    let delete_mode = use_state(|| false);
    let disarm_timer = use_mut_ref(|| None::<Timeout>);
    let refresh = use_state(|| 0u32);

    // Effect: Fetch data on every navigation, even to the same URL
    {
        let query = query.clone();
        let response_state = response_state.clone();
        let selected_executions = selected_executions.clone();
        let delete_armed = delete_armed.clone();
        let disarm_timer = disarm_timer.clone();
        let refresh = *refresh;
        let prefix_ref = prefix_ref.clone();
        let deployment_id_ref = deployment_id_ref.clone();
        let component_digest_ref = component_digest_ref.clone();
        let notifications = notifications.clone();
        let ffqn_prefix_state = ffqn_prefix_state.clone();

        use_effect_with(
            (query, location.id(), refresh),
            move |(query_params, _, _)| {
                let query_params = query_params.clone();
                selected_executions.set(BTreeSet::new());
                delete_armed.set(false);
                *disarm_timer.borrow_mut() = None;

                spawn_local(async move {
                    // Attempt to sync text values from the actual filter into text boxes.
                    if let Some(input) = prefix_ref.cast::<HtmlInputElement>() {
                        input.set_value(
                            query_params
                                .execution_id_prefix
                                .as_deref()
                                .unwrap_or_default(),
                        )
                    }
                    if let Some(input) = deployment_id_ref.cast::<HtmlInputElement>() {
                        input.set_value(query_params.deployment_id.as_deref().unwrap_or_default())
                    }
                    if let Some(input) = component_digest_ref.cast::<HtmlInputElement>() {
                        input
                            .set_value(query_params.component_digest.as_deref().unwrap_or_default())
                    }
                    ffqn_prefix_state.set(query_params.ffqn_prefix.clone().unwrap_or_default());

                    let page_size = 10;
                    let mut rest_query = vec![
                        ("show_derived", query_params.show_derived.to_string()),
                        ("length", page_size.to_string()),
                        ("including_cursor", query_params.include_cursor.to_string()),
                        (
                            "direction",
                            match query_params.direction.unwrap_or_default() {
                                Direction::Older => "older",
                                Direction::Newer => "newer",
                            }
                            .to_string(),
                        ),
                    ];
                    if query_params.hides_webhooks() {
                        rest_query.push((
                            "exclude_component_type",
                            ComponentType::WebhookEndpoint.to_string(),
                        ));
                    }
                    if let Some(upgrade) = query_params.upgrade {
                        rest_query.push((upgrade.as_str(), "true".to_string()));
                    }
                    if let Some(cursor) = query_params.cursor {
                        rest_query.push(("cursor", cursor));
                    }
                    if let Some(value) = query_params.ffqn_prefix {
                        rest_query.push(execution_function_filter(value));
                    }
                    for (key, value) in [
                        ("execution_id_prefix", query_params.execution_id_prefix),
                        ("component_digest", query_params.component_digest),
                        ("deployment_id", query_params.deployment_id),
                    ] {
                        if let Some(value) = value.filter(|value| !value.is_empty()) {
                            rest_query.push((key, value));
                        }
                    }
                    if let Some(status) = query_params.status {
                        for value in status.0 {
                            rest_query.push(("state", value.as_str().to_string()));
                        }
                    }
                    debug!("Fetching executions with query: {rest_query:?}");
                    let response = rest::executions::list(&rest_query).await;

                    match response {
                        Ok(executions) => response_state.set(Some(executions)),
                        Err(e) => {
                            error!("Failed to list executions: {:?}", e);
                            notifications.push(Notification::error(format!(
                                "Failed to list executions: {}",
                                e
                            )));
                        }
                    }
                })
            },
        );
    }

    // Clicked on "Filter / Refresh"
    let on_apply_filters = {
        let navigator = navigator.clone();
        let query = query.clone();
        let prefix_ref = prefix_ref.clone();
        let deployment_id_ref = deployment_id_ref.clone();
        let component_digest_ref = component_digest_ref.clone();
        let ffqn_prefix_state = ffqn_prefix_state.clone();
        Callback::from(move |_| {
            let mut new_query = query.clone();
            // Reset cursor when changing filters to start from top
            new_query.cursor = None;
            new_query.direction = None;
            new_query.include_cursor = false;

            let ffqn = (*ffqn_prefix_state).clone();
            new_query.ffqn_prefix = (!ffqn.is_empty()).then_some(ffqn);

            let prefix = prefix_ref.cast::<HtmlInputElement>().unwrap().value();
            new_query.execution_id_prefix = (!prefix.is_empty()).then_some(prefix);

            let deployment_id = deployment_id_ref
                .cast::<HtmlInputElement>()
                .unwrap()
                .value();
            new_query.deployment_id = (!deployment_id.is_empty()).then_some(deployment_id);

            let component_digest = component_digest_ref
                .cast::<HtmlInputElement>()
                .unwrap()
                .value();
            new_query.component_digest = (!component_digest.is_empty()).then_some(component_digest);

            let _ = navigator.push_with_query(&Route::ExecutionList, &new_query);
        })
    };

    let on_toggle_derived = {
        let navigator = navigator.clone();
        let query = query.clone();
        Callback::from(move |e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            let mut new_query = query.clone();
            new_query.show_derived = input.checked();
            let _ = navigator.push_with_query(&Route::ExecutionList, &new_query);
        })
    };

    let on_toggle_webhooks = {
        let navigator = navigator.clone();
        let query = query.clone();
        Callback::from(move |e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            let mut new_query = query.clone();
            new_query.show_webhooks = input.checked();
            new_query.cursor = None;
            new_query.direction = None;
            new_query.include_cursor = false;
            let _ = navigator.push_with_query(&Route::ExecutionList, &new_query);
        })
    };

    let on_upgrade_change = {
        let navigator = navigator.clone();
        let query = query.clone();
        Callback::from(move |e: Event| {
            let select: web_sys::HtmlSelectElement = e.target_unchecked_into();
            let mut new_query = query.clone();
            new_query.upgrade = match select.value().as_str() {
                "outdated" => Some(UpgradeFilter::Outdated),
                "upgrade_failed" => Some(UpgradeFilter::UpgradeFailed),
                _ => None,
            };
            new_query.cursor = None;
            new_query.direction = None;
            new_query.include_cursor = false;
            let _ = navigator.push_with_query(&Route::ExecutionList, &new_query);
        })
    };

    let on_toggle_show_details = {
        let navigator = navigator.clone();
        let query = query.clone();
        Callback::from(move |e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            let mut new_query = query.clone();
            new_query.show_details = input.checked();
            let _ = navigator.push_with_query(&Route::ExecutionList, &new_query);
        })
    };
    let on_status_change = {
        let navigator = navigator.clone();
        let query = query.clone();
        Callback::from(move |e: Event| {
            let select: web_sys::HtmlSelectElement = e.target_unchecked_into();
            let mut new_query = query.clone();
            new_query.status = StatusFilterList::from_str(&select.value()).ok();
            // Reset cursor when changing filters to start from top
            new_query.cursor = None;
            new_query.direction = None;
            new_query.include_cursor = false;
            let _ = navigator.push_with_query(&Route::ExecutionList, &new_query);
        })
    };
    let on_apply_ffqn_prefix = {
        let navigator = navigator.clone();
        let query = query.clone();
        let prefix_ref = prefix_ref.clone();
        let deployment_id_ref = deployment_id_ref.clone();
        let component_digest_ref = component_digest_ref.clone();
        let ffqn_prefix_state = ffqn_prefix_state.clone();
        Callback::from(move |ffqn_prefix: Option<String>| {
            ffqn_prefix_state.set(ffqn_prefix.clone().unwrap_or_default());

            let mut new_query = query.clone();
            new_query.cursor = None;
            new_query.direction = None;
            new_query.include_cursor = false;
            new_query.ffqn_prefix = ffqn_prefix;

            let prefix = prefix_ref.cast::<HtmlInputElement>().unwrap().value();
            new_query.execution_id_prefix = (!prefix.is_empty()).then_some(prefix);

            let deployment_id = deployment_id_ref
                .cast::<HtmlInputElement>()
                .unwrap()
                .value();
            new_query.deployment_id = (!deployment_id.is_empty()).then_some(deployment_id);

            let component_digest = component_digest_ref
                .cast::<HtmlInputElement>()
                .unwrap()
                .value();
            new_query.component_digest = (!component_digest.is_empty()).then_some(component_digest);

            let _ = navigator.push_with_query(&Route::ExecutionList, &new_query);
        })
    };

    // Render logic
    if let Some(response) = response_state.deref() {
        let component_names: HashMap<_, _> = app_state
            .components_by_id
            .keys()
            .map(|id| (&id.component_digest, id.name.to_string()))
            .collect();
        let rows = response.iter().map(|item| {
            let execution = &item.execution;
            let ffqn: FunctionFqn = execution.ffqn.clone();
            let status = Some(execution.pending_state.clone());
            let execution_id = execution.execution_id.clone();
            let deployment_id = execution.deployment_id;
            let component_digest = &execution.component_digest;

            let hide_submit = !app_state.ffqns_to_details.contains_key(&ffqn);
            let is_top_level = execution_id.parent_id().is_none();
            let on_selection_toggle = {
                let selected_executions = selected_executions.clone();
                let delete_armed = delete_armed.clone();
                let disarm_timer = disarm_timer.clone();
                let execution_id = execution_id.clone();
                Callback::from(move |event: Event| {
                    let input: HtmlInputElement = event.target_unchecked_into();
                    let mut selected = selected_executions.deref().clone();
                    if input.checked() {
                        selected.insert(execution_id.to_string());
                    } else {
                        selected.remove(&execution_id.to_string());
                    }
                    selected_executions.set(selected);
                    delete_armed.set(false);
                    *disarm_timer.borrow_mut() = None;
                })
            };

            let created_at: JiffTimestamp = execution.created_at;
            // Prefer the live status polled by `ExecutionStatus` over the fetched one.
            let current_status = status_cache
                .statuses
                .get(&execution_id)
                .and_then(extract_status)
                .or_else(|| status.clone());
            let durated = if let Some(PendingState::Finished(finished)) = &current_status {
                Some(finished.finished_at.duration_since(execution.first_scheduled_at))
            } else {
                None
            };
            html! {
                <article key={execution_id.to_string()} class="execution-list-item">
                    <div class="execution-summary">
                        <div class="execution-title">
                            if *delete_mode && is_top_level {
                                <input
                                    type="checkbox"
                                    class="execution-select"
                                    title="Select execution tree for deletion"
                                    aria-label={format!("Select execution {execution_id}")}
                                    checked={selected_executions.contains(&execution_id.to_string())}
                                    onchange={on_selection_toggle}
                                    disabled={*delete_in_flight}
                                />
                            }
                            <Link<Route> to={Route::ExecutionTrace { execution_id: execution_id.clone() }}>
                                <span class="execution-id">{execution_id.to_string()}</span>
                            </Link<Route>>
                        </div>
                        <div class="execution-function">
                            <FfqnWithLinks ffqn={ffqn.clone()} fully_qualified={true} {hide_submit} />
                        </div>
                        <div class="execution-component" title={format!("Component digest: {component_digest}")}>
                            { execution.component_type.as_icon_html() }
                            <Link<Route, ExecutionQuery>
                                to={Route::ExecutionList}
                                query={ExecutionQuery { component_digest: Some(component_digest.to_string()), show_derived: true, ..Default::default() }}
                            >
                                { component_names.get(component_digest).cloned().unwrap_or_else(|| component_digest.to_string()) }
                            </Link<Route, ExecutionQuery>>
                        </div>
                    </div>
                    <div class="execution-aside">
                        <div class="execution-status">
                            <ExecutionStatus status={status} execution_id={execution_id.clone()} />
                        </div>
                        <div class="execution-timing">
                            <span>
                                {"Created "}<Timestamp target={created_at} default_mode={TimeMode::Relative} />
                            </span>
                            if let Some(durated) = durated {
                                <span class="execution-duration" title={durated.to_string()}>
                                    {"Took "}
                                    {human_formatted_timedelta(durated, TimeGranularity::Fine)}
                                </span>
                            }
                        </div>
                    </div>
                    if query.show_details {
                        <div class="execution-identifiers">
                            <span class="execution-detail-id" title={format!("Deployment ID: {deployment_id}")}>
                                {"Deployment "}{ deployment_id }
                            </span>
                            <span class="execution-detail-id" title={format!("Component digest: {component_digest}")}>
                                {"Component "}{ component_digest }
                            </span>
                        </div>
                    }
                </article>
            }
        }).collect::<Vec<_>>();

        let active_filter_count = usize::from(query.show_derived)
            + usize::from(query.show_details)
            + usize::from(query.execution_id_prefix.is_some())
            + usize::from(query.ffqn_prefix.is_some())
            + usize::from(query.component_digest.is_some())
            + usize::from(query.deployment_id.is_some())
            + usize::from(query.status.is_some())
            + usize::from(query.show_webhooks)
            + usize::from(query.upgrade.is_some());

        let newer_page_query = if let Some(exe) = response.first() {
            let mut query = query.clone();
            query.cursor = Some(exe.cursor.clone());
            query.direction = Some(Direction::Newer);
            query.include_cursor = false;
            Some(query)
        } else if let Some(direction) = query.direction
            && direction == Direction::Older
            && !query.include_cursor
            && query.cursor.is_some()
        {
            Some(query.clone().flip(direction))
        } else {
            None
        };
        let older_page_query = if let Some(exe) = response.last() {
            let mut query = query.clone();
            query.cursor = Some(exe.cursor.clone());
            query.direction = Some(Direction::Older);
            query.include_cursor = false;
            Some(query)
        } else if let Some(direction) = query.direction
            && direction == Direction::Newer
            && !query.include_cursor
            && query.cursor.is_some()
        {
            Some(query.clone().flip(direction))
        } else {
            None
        };
        let latest_query = ExecutionQuery {
            cursor: None,
            direction: None,
            include_cursor: false,
            ..query.clone()
        };

        let on_force_non_terminal_change = {
            let delete_force_non_terminal = delete_force_non_terminal.clone();
            let delete_armed = delete_armed.clone();
            let disarm_timer = disarm_timer.clone();
            Callback::from(move |event: Event| {
                let input: HtmlInputElement = event.target_unchecked_into();
                delete_force_non_terminal.set(input.checked());
                delete_armed.set(false);
                *disarm_timer.borrow_mut() = None;
            })
        };

        let on_delete_click = {
            let selected = selected_executions.deref().clone();
            let force_non_terminal = *delete_force_non_terminal;
            let is_armed = *delete_armed;
            let delete_armed = delete_armed.clone();
            let delete_in_flight = delete_in_flight.clone();
            let disarm_timer = disarm_timer.clone();
            let notifications = notifications.clone();
            let refresh = refresh.clone();
            Callback::from(move |_| {
                if selected.is_empty() || *delete_in_flight {
                    return;
                }
                if !is_armed {
                    delete_armed.set(true);
                    let delete_armed = delete_armed.clone();
                    *disarm_timer.borrow_mut() =
                        Some(Timeout::new(10000, move || delete_armed.set(false)));
                    return;
                }
                delete_armed.set(false);
                *disarm_timer.borrow_mut() = None;
                delete_in_flight.set(true);
                let selected = selected.clone();
                let delete_in_flight = delete_in_flight.clone();
                let notifications = notifications.clone();
                let refresh = refresh.clone();
                spawn_local(async move {
                    let mut deleted = 0;
                    let mut already_absent = 0;
                    let mut failures = Vec::new();
                    for execution_id in selected {
                        match rest::admin::delete_execution_tree(&execution_id, force_non_terminal)
                            .await
                        {
                            Ok(result) if result.deleted => deleted += 1,
                            Ok(result) if result.already_deleted => already_absent += 1,
                            Ok(_) => {
                                failures.push(format!("{execution_id}: server did not delete it"))
                            }
                            Err(error) => failures.push(format!("{execution_id}: {error}")),
                        }
                    }
                    delete_in_flight.set(false);
                    if deleted + already_absent > 0 {
                        let mut message = format!("Deleted {deleted} execution tree(s)");
                        if already_absent > 0 {
                            message.push_str(&format!("; {already_absent} already absent"));
                        }
                        notifications.push(Notification::success(message));
                    }
                    if !failures.is_empty() {
                        notifications.push(Notification::error(format!(
                            "Failed to delete {} execution tree(s): {}",
                            failures.len(),
                            failures.join("; ")
                        )));
                    }
                    refresh.set((*refresh).wrapping_add(1));
                });
            })
        };
        let selected_count = selected_executions.len();
        let set_delete_mode = |enabled: bool| {
            let delete_mode = delete_mode.clone();
            let selected_executions = selected_executions.clone();
            let delete_armed = delete_armed.clone();
            let disarm_timer = disarm_timer.clone();
            Callback::from(move |_| {
                delete_mode.set(enabled);
                selected_executions.set(BTreeSet::new());
                delete_armed.set(false);
                *disarm_timer.borrow_mut() = None;
            })
        };
        html! {
            <ContextProvider<StatusCacheContext> context={status_cache}>
                <div class="execution-list-header">
                    <h3>{"Executions"}</h3>
                    <TimeDisplayControl default_mode={TimeMode::Relative} />
                </div>

                <details class="executions-filter" open={active_filter_count > 0}>
                    <summary>
                        <span>{"Filters and display"}</span>
                        if active_filter_count > 0 {
                            <span class="filter-count">
                                {active_filter_count}{" active"}
                            </span>
                        }
                    </summary>
                    <div class="execution-filter-options">
                        <label class="filter-toggle">
                            <input
                                type="checkbox"
                                checked={query.show_derived}
                                onchange={on_toggle_derived}
                            />
                            <span>{"Include derived"}</span>
                        </label>
                        <label
                            class="filter-toggle"
                            title={(!query.show_webhooks && !query.hides_webhooks()).then_some(
                                "Webhooks are shown while filtering by execution ID, function or component"
                            )}
                        >
                            <input
                                type="checkbox"
                                checked={!query.hides_webhooks()}
                                disabled={!query.show_webhooks && !query.hides_webhooks()}
                                onchange={on_toggle_webhooks}
                            />
                            <span>{"Include webhooks"}</span>
                        </label>
                        <label class="filter-toggle">
                            <input
                                type="checkbox"
                                checked={query.show_details}
                                onchange={on_toggle_show_details}
                            />
                            <span>{"Show IDs"}</span>
                        </label>
                    </div>
                    <div class="execution-filter-fields">
                        <input
                            type="text"
                            ref={prefix_ref.clone()}
                            placeholder="Execution ID prefix"
                            value={(query.execution_id_prefix).clone()}
                        />
                        <FunctionPrefixInput
                            value={(*ffqn_prefix_state).clone()}
                            on_apply={on_apply_ffqn_prefix}
                        />
                        <input
                            type="text"
                            ref={deployment_id_ref.clone()}
                            placeholder="Deployment ID"
                            value={(query.deployment_id).clone()}
                        />
                        <input
                            type="text"
                            ref={component_digest_ref.clone()}
                            placeholder="Component digest"
                            value={(query.component_digest).clone()}
                        />
                        <select onchange={on_status_change} title="Filter by execution status">
                            {{
                                let current = query.status.as_ref().map(ToString::to_string).unwrap_or_default();
                                let in_progress = StatusFilterList::in_progress().to_string();
                                let unfinished = StatusFilterList::unfinished().to_string();
                                html! {<>
                                    <option value="" selected={current.is_empty()}>{"Any status"}</option>
                                    <option
                                        value={in_progress.clone()}
                                        selected={current == in_progress}
                                        title="Locked, pending or blocked"
                                    >
                                        {"In progress"}
                                    </option>
                                    <option
                                        value={unfinished.clone()}
                                        selected={current == unfinished}
                                        title="Any status except finished"
                                    >
                                        {"Unfinished"}
                                    </option>
                                    { for StatusFilter::ALL.into_iter().map(|status| html! {
                                        <option
                                            value={status.as_str()}
                                            selected={current == status.as_str()}
                                        >
                                            {status.label()}
                                        </option>
                                    })}
                                </>}
                            }}
                        </select>
                        <select
                            onchange={on_upgrade_change}
                            title="Unfinished executions compared to the active deployment"
                        >
                            <option value="" selected={query.upgrade.is_none()}>{"Any version"}</option>
                            <option
                                value="outdated"
                                selected={query.upgrade == Some(UpgradeFilter::Outdated)}
                                title="Component is not part of the active deployment"
                            >
                                {"Outdated"}
                            </option>
                            <option
                                value="upgrade_failed"
                                selected={query.upgrade == Some(UpgradeFilter::UpgradeFailed)}
                                title="Auto-upgrade to the active deployment failed"
                            >
                                {"Upgrade failed"}
                            </option>
                        </select>
                    </div>
                    <div class="execution-filter-actions">
                        <button class="filter-apply" onclick={&on_apply_filters}>{"Apply filters"}</button>
                        if active_filter_count > 0 {
                            <Link<Route, ExecutionQuery> to={Route::ExecutionList} query={Some(ExecutionQuery::default())}>
                                {"Clear"}
                            </Link<Route, ExecutionQuery>>
                        }
                    </div>
                </details>

                if rows.is_empty() {
                    <div class="execution-list-empty">{"No executions match these filters."}</div>
                } else {
                    <div class="execution-list">{ rows }</div>
                }

                <div class="execution-selection-actions">
                    if *delete_mode {
                        <span class="execution-delete-hint">{"Select top-level execution trees to delete"}</span>
                        <div class="execution-delete-group">
                            <label class="execution-delete-force">
                                <input type="checkbox" checked={*delete_force_non_terminal}
                                    onchange={on_force_non_terminal_change} disabled={*delete_in_flight} />
                                {"Include non-terminal executions"}
                            </label>
                            <button class={classes!("action-button", "execution-delete-button", (*delete_armed).then_some("armed"))}
                                onclick={on_delete_click} disabled={*delete_in_flight || selected_count == 0}
                                title={if *delete_force_non_terminal {
                                    "Delete selected execution trees, including unfinished ones; trees of the active deployment stay protected"
                                } else {
                                    "Delete selected finished execution trees, including child executions"
                                }}>
                                {if *delete_in_flight {
                                    "Deleting...".to_owned()
                                } else if selected_count == 0 {
                                    "Delete selected".to_owned()
                                } else if *delete_armed {
                                    format!("Confirm delete {selected_count}")
                                } else {
                                    format!("Delete selected ({selected_count})")
                                }}
                            </button>
                            <button class="action-button" onclick={set_delete_mode(false)} disabled={*delete_in_flight}>
                                {"Cancel"}
                            </button>
                        </div>
                    } else {
                        <div class="execution-delete-group">
                            <button class="action-button" onclick={set_delete_mode(true)}
                                title="Select execution trees to delete">
                                {"Delete…"}
                            </button>
                        </div>
                    }
                </div>

                <div class="pagination">
                    {page_link(Route::ExecutionList, Some(latest_query), "Latest")}
                    {page_link(Route::ExecutionList, newer_page_query, "← Newer")}
                    {page_link(Route::ExecutionList, older_page_query, "Older →")}
                </div>

            </ContextProvider<StatusCacheContext>>
        }
    } else {
        html! { <p>{"Loading..."}</p> }
    }
}
