use crate::{
    app::{AppState, Route},
    components::{
        execution_list_page::{ExecutionQuery, StatusFilterList, UpgradeFilter},
        notification::{Notification, NotificationContext},
        pagination::page_link,
        time_display::{TimeDisplayControl, TimeMode, Timestamp},
    },
    rest,
};
use concepts::prefixed_ulid::DeploymentId;
use gloo::timers::callback::Timeout;
use log::{debug, error};
use rest_types::deployment::{DeploymentComponentType, DeploymentStateSer, DeploymentStatusSer};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ops::Deref;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlInputElement;
use yew::prelude::*;
use yew_router::prelude::*;

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct DeploymentQuery {
    pub cursor: Option<DeploymentCursor>,
    pub direction: Option<Direction>,
    #[serde(default)]
    pub include_cursor: bool,
}

impl DeploymentQuery {
    fn flip(mut self, old_direction: Direction) -> DeploymentQuery {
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeploymentCursor(DeploymentId);

impl DeploymentCursor {
    fn from_deployment(deployment: &DeploymentStateSer) -> Self {
        DeploymentCursor(deployment.deployment_id)
    }
}

fn exec_activity_count(summary: &DeploymentStateSer) -> Option<u32> {
    summary.component_summary.as_ref().map(|component_summary| {
        component_summary
            .components
            .iter()
            .filter(|component| component.component_type == DeploymentComponentType::ActivityExec)
            .map(|component| component.count)
            .sum()
    })
}

/// A deployment is "empty" when its component summary reports no components.
fn is_empty_deployment(summary: &DeploymentStateSer) -> bool {
    summary
        .component_summary
        .as_ref()
        .is_some_and(|component_summary| {
            component_summary
                .components
                .iter()
                .all(|component| component.count == 0)
        })
}

#[component(DeploymentListPage)]
pub fn deployment_list_page() -> Html {
    let location = use_location().expect("should be called inside a router");
    let navigator = use_navigator().expect("should be called inside a router");
    let notifications =
        use_context::<NotificationContext>().expect("NotificationContext should be provided");

    // Get current deployment ID from AppState to trigger refresh on change
    let app_state = use_context::<AppState>().expect("AppState context must be provided");
    let current_deployment_id = app_state.current_deployment_id;

    // Deserialize query from URL or use default
    let query = location.query::<DeploymentQuery>().unwrap_or_default();

    // State to hold the API response
    let response_state = use_state(|| None);

    // Selection serves both comparison and deletion.
    let selected_deployments = use_state(BTreeSet::<DeploymentId>::new);
    let delete_executions = use_state(|| false);
    let delete_armed = use_state(|| false);
    let delete_in_flight = use_state(|| false);
    let disarm_timer = use_mut_ref(|| None::<Timeout>);
    let refresh = use_state(|| 0u32);

    // Effect: Fetch data on every navigation (even to the same URL) or deployment change
    {
        let query = query.clone();
        let response_state = response_state.clone();
        let notifications = notifications.clone();
        let delete_armed = delete_armed.clone();
        let disarm_timer = disarm_timer.clone();
        let refresh = *refresh;

        use_effect_with(
            (query, current_deployment_id, location.id(), refresh),
            move |(query_params, _, _, _)| {
                let query_params = query_params.clone();
                delete_armed.set(false);
                *disarm_timer.borrow_mut() = None;

                spawn_local(async move {
                    let page_size = 10;
                    let direction = match query_params.direction.unwrap_or_default() {
                        Direction::Older => "older",
                        Direction::Newer => "newer",
                    };
                    debug!("Fetching deployments with direction: {direction}");
                    let response = rest::deployments::list(
                        query_params.cursor.as_ref().map(|cursor| &cursor.0),
                        direction,
                        page_size,
                        query_params.include_cursor,
                        false,
                        true,
                    )
                    .await;

                    match response {
                        Ok(deployments) => response_state.set(Some(deployments)),
                        Err(e) => {
                            error!("Failed to list deployments: {:?}", e);
                            notifications.push(Notification::error(format!(
                                "Failed to list deployments: {}",
                                e
                            )));
                        }
                    }
                })
            },
        );
    }

    // Clicked on "Latest" - reset to default query
    // Render logic
    if let Some(response) = response_state.deref() {
        let rows = response.iter()
            .map(|deployment_summary| {
                let deployment = deployment_summary;
                let deployment_id = deployment.deployment_id;
                let description = deployment
                    .description
                    .as_deref()
                    .filter(|description| !description.trim().is_empty());
                let status_badge = match deployment.status {
                    DeploymentStatusSer::Active => {
                        html! { <span class="badge current">{"Current"}</span> }
                    }
                    DeploymentStatusSer::Enqueued => {
                        html! { <span class="badge enqueued">{"Enqueued"}</span> }
                    }
                    DeploymentStatusSer::Inactive => html! {},
                };
                let exec_badge = match exec_activity_count(deployment_summary) {
                    Some(0) => html! {},
                    Some(exec_count) => html! {
                            <span class="badge dangerous-exec" title={format!(
                                "This deployment includes {exec_count} exec activities, which run as native processes"
                            )}>{"⚠ Exec"}</span>
                    },
                    None => html! {
                        <span
                            class="badge dangerous-exec"
                            title="Component summary was not returned; native activity status is unknown"
                        >
                            {"⚠ Native activities unknown"}
                        </span>
                    },
                };
                let empty_badge = if is_empty_deployment(deployment_summary) {
                    html! {
                        <span class="badge empty" title="This deployment contains no components">
                            {"empty"}
                        </span>
                    }
                } else {
                    html! {}
                };

                let deployed_at = deployment.last_active_at;
                let deployment_age = match (deployment.status, deployed_at) {
                    (DeploymentStatusSer::Active, Some(deployed_at)) => html! {
                        <span>
                            {"Deployed "}<Timestamp target={deployed_at} default_mode={TimeMode::Relative} />
                        </span>
                    },
                    (_, Some(deployed_at)) => html! {
                        <span>
                            {"Last deployed "}<Timestamp target={deployed_at} default_mode={TimeMode::Relative} />
                        </span>
                    },
                    _ => html! { <span class="not-deployed">{"Not deployed yet"}</span> },
                };
                // The list is ordered by `updated_at`; rc.15 servers do not report it.
                let updated_at = deployment.updated_at.unwrap_or(deployment.created_at);

                let DeploymentStateSer {
                    locked,
                    pending,
                    scheduled,
                    blocked,
                    paused,
                    cancelling,
                    finished_ok,
                    finished_error,
                    finished_execution_failure,
                    outdated,
                    upgrade_failed,
                    ..
                } = *deployment_summary;
                let in_progress = locked + pending + blocked;
                let total = locked
                    + pending
                    + scheduled
                    + blocked
                    + paused
                    + cancelling
                    + finished_ok
                    + finished_error
                    + finished_execution_failure;
                let all_executions_query = ExecutionQuery {
                    deployment_id: Some(deployment_id.to_string()),
                    show_webhooks: true,
                    ..Default::default()
                };
                let in_progress_query = ExecutionQuery {
                    deployment_id: Some(deployment_id.to_string()),
                    status: Some(StatusFilterList::in_progress()),
                    show_webhooks: true,
                    ..Default::default()
                };
                let outdated_query = ExecutionQuery {
                    upgrade: Some(UpgradeFilter::Outdated),
                    show_webhooks: true,
                    ..Default::default()
                };
                let upgrade_failed_query = ExecutionQuery {
                    upgrade: Some(UpgradeFilter::UpgradeFailed),
                    show_webhooks: true,
                    ..Default::default()
                };

                let on_selection_toggle = {
                    let selected_deployments = selected_deployments.clone();
                    let delete_armed = delete_armed.clone();
                    let disarm_timer = disarm_timer.clone();
                    Callback::from(move |event: Event| {
                        let input: HtmlInputElement = event.target_unchecked_into();
                        let mut selected = selected_deployments.deref().clone();
                        if input.checked() {
                            selected.insert(deployment_id);
                        } else {
                            selected.remove(&deployment_id);
                        }
                        selected_deployments.set(selected);
                        delete_armed.set(false);
                        *disarm_timer.borrow_mut() = None;
                    })
                };

                html! {
                    <article
                        key={deployment_id.to_string()}
                        class="deployment-list-item"
                    >
                        <label class="deployment-compare" title="Select for comparison or deletion">
                            <input
                                type="checkbox"
                                aria-label={format!("Select deployment {deployment_id}")}
                                checked={selected_deployments.contains(&deployment_id)}
                                onchange={on_selection_toggle}
                                disabled={*delete_in_flight}
                            />
                        </label>
                        <div class="deployment-summary">
                            <div class="deployment-title">
                                <Link<Route> to={Route::DeploymentDetail {
                                    deployment_id,
                                }}>
                                    if let Some(description) = description {
                                        <span class="deployment-name">{ description }</span>
                                    } else {
                                        <span class="deployment-name deployment-id-primary">{deployment_id.to_string()}</span>
                                    }
                                </Link<Route>>
                                {status_badge}
                                {exec_badge}
                                {empty_badge}
                            </div>
                            if description.is_some() {
                                <div class="deployment-id">{ deployment_id.to_string() }</div>
                            }
                        </div>
                        <div class="deployment-activity">
                            { deployment_age }
                            <span class="deployment-updated">
                                {"Updated "}<Timestamp target={updated_at} default_mode={TimeMode::Relative} />
                            </span>
                        </div>
                        <div class="deployment-execution-counts">
                            if total > 0 {
                                <Link<Route, ExecutionQuery>
                                    to={Route::ExecutionList}
                                    query={all_executions_query}
                                >
                                    {total}{if total == 1 { " execution" } else { " executions" }}
                                </Link<Route, ExecutionQuery>>
                            } else {
                                <span class="zero-executions">{"0 executions"}</span>
                            }
                            if in_progress > 0 {
                                <Link<Route, ExecutionQuery>
                                    classes="in-progress-count"
                                    to={Route::ExecutionList}
                                    query={in_progress_query}
                                >
                                    {in_progress}{" in progress"}
                                </Link<Route, ExecutionQuery>>
                            }
                            if outdated > 0 {
                                <Link<Route, ExecutionQuery>
                                    classes="outdated-count"
                                    to={Route::ExecutionList}
                                    query={outdated_query}
                                >
                                    {outdated}{" outdated"}
                                </Link<Route, ExecutionQuery>>
                            }
                            if upgrade_failed > 0 {
                                <Link<Route, ExecutionQuery>
                                    classes="upgrade-failed-count"
                                    to={Route::ExecutionList}
                                    query={upgrade_failed_query}
                                >
                                    {upgrade_failed}{" upgrade failed"}
                                </Link<Route, ExecutionQuery>>
                            }
                        </div>
                    </article>
                }
            })
            .collect::<Vec<_>>();

        // Deployment IDs are `Dep_<ULID>` so the lexicographic order matches creation order;
        // diff from the older to the newer deployment.
        let diff_route = {
            let mut selected = selected_deployments.iter();
            match (selected.next(), selected.next(), selected.next()) {
                (Some(older), Some(newer), None) => Some(Route::DeploymentDiff {
                    from: *older,
                    to: *newer,
                }),
                _ => None,
            }
        };
        let navigator_for_diff = navigator.clone();

        // Calculate cursors for pagination
        let newer_page_query = if let Some(deployment) = response.first() {
            let mut query = query.clone();
            query.cursor = Some(DeploymentCursor::from_deployment(deployment));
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

        let older_page_query = if let Some(deployment) = response.last() {
            let mut query = query.clone();
            query.cursor = Some(DeploymentCursor::from_deployment(deployment));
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

        let on_delete_executions_change = {
            let delete_executions = delete_executions.clone();
            let delete_armed = delete_armed.clone();
            let disarm_timer = disarm_timer.clone();
            Callback::from(move |event: Event| {
                let input: HtmlInputElement = event.target_unchecked_into();
                delete_executions.set(input.checked());
                delete_armed.set(false);
                *disarm_timer.borrow_mut() = None;
            })
        };

        let on_delete_click = {
            let selected = selected_deployments.deref().clone();
            let include_executions = *delete_executions;
            let is_armed = *delete_armed;
            let delete_armed = delete_armed.clone();
            let delete_in_flight = delete_in_flight.clone();
            let selected_deployments = selected_deployments.clone();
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
                    *disarm_timer.borrow_mut() = Some(Timeout::new(10000, move || {
                        delete_armed.set(false);
                    }));
                } else {
                    delete_armed.set(false);
                    *disarm_timer.borrow_mut() = None;
                    delete_in_flight.set(true);
                    let selected_deployments = selected_deployments.clone();
                    let delete_in_flight = delete_in_flight.clone();
                    let notifications = notifications.clone();
                    let refresh = refresh.clone();
                    let selected = selected.clone();
                    spawn_local(async move {
                        let mut deleted = 0;
                        let mut already_absent = 0;
                        let mut removed_trees = 0;
                        let mut failures = Vec::new();
                        let mut failed_ids = BTreeSet::new();
                        for deployment_id in selected {
                            match rest::deployments::delete(&deployment_id, include_executions)
                                .await
                            {
                                Ok(result) if result.deleted => {
                                    deleted += 1;
                                    removed_trees += result.deleted_execution_trees;
                                }
                                Ok(result) if result.already_deleted => already_absent += 1,
                                Ok(_) => {
                                    failures
                                        .push(format!("{deployment_id}: server did not delete it"));
                                    failed_ids.insert(deployment_id);
                                }
                                Err(error) => {
                                    failures.push(format!("{deployment_id}: {error}"));
                                    failed_ids.insert(deployment_id);
                                }
                            }
                        }
                        delete_in_flight.set(false);
                        selected_deployments.set(failed_ids);
                        if deleted + already_absent > 0 {
                            let mut message = format!(
                                "Deleted {deleted} deployment(s) and {removed_trees} execution tree(s)"
                            );
                            if already_absent > 0 {
                                message.push_str(&format!("; {already_absent} already absent"));
                            }
                            notifications.push(Notification::success(message));
                            refresh.set((*refresh).wrapping_add(1));
                        }
                        if !failures.is_empty() {
                            notifications.push(Notification::error(format!(
                                "Failed to delete {} deployment(s): {}",
                                failures.len(),
                                failures.join("; ")
                            )));
                        }
                    });
                }
            })
        };

        let selected_count = selected_deployments.len();

        html! {
            <>
                <div class="deployment-list-header">
                    <h3>{"Deployments"}</h3>
                    <TimeDisplayControl default_mode={TimeMode::Relative} />
                </div>

                <div class="deployment-list">{ rows }</div>

                <div class="deployment-selection-actions">
                    if let Some(diff_route) = diff_route {
                        <button class="action-button" onclick={move |_| navigator_for_diff.push(&diff_route)} disabled={*delete_in_flight}>
                            {"Compare selected"}
                        </button>
                    } else {
                        <button class="action-button" disabled={true} title="Select exactly two deployments">
                            {"Compare selected"}
                        </button>
                    }
                    <div class="deployment-delete-group">
                        <label class={classes!("deployment-delete-executions", (selected_count == 0).then_some("disabled"))}>
                            <input type="checkbox" checked={*delete_executions}
                                onchange={on_delete_executions_change} disabled={*delete_in_flight || selected_count == 0} />
                            {"Also delete execution trees"}
                        </label>
                        <button class={classes!("action-button", "deployment-delete-button", (*delete_armed).then_some("armed"))}
                            onclick={on_delete_click} disabled={selected_count == 0 || *delete_in_flight}
                            title={if *delete_executions {
                                "Delete selected deployments and their execution trees; running executions remain protected"
                            } else {
                                "Delete selected deployments without deleting execution trees"
                            }}>
                            {if *delete_in_flight {
                                "Deleting...".to_owned()
                            } else if *delete_armed {
                                format!("Confirm delete {selected_count}")
                            } else {
                                format!("Delete selected ({selected_count})")
                            }}
                        </button>
                    </div>
                </div>

                <div class="pagination">
                    {page_link(Route::DeploymentList, Some(DeploymentQuery::default()), "Latest")}
                    {page_link(Route::DeploymentList, newer_page_query, "← Newer")}
                    {page_link(Route::DeploymentList, older_page_query, "Older →")}
                </div>
            </>
        }
    } else {
        html! { <p>{"Loading..."}</p> }
    }
}
