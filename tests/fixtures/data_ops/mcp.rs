use std::time::Duration;

use lazydb::data_ops::DataJobRecord;
use rmcp::{Peer, RoleClient, model::CallToolRequestParams};
use serde_json::{Value, json};

pub async fn call_tool(
    client: &Peer<RoleClient>,
    name: &str,
    input: Value,
) -> Result<Value, String> {
    let result = client
        .call_tool(
            CallToolRequestParams::new(name.to_owned())
                .with_arguments(input.as_object().unwrap().clone()),
        )
        .await
        .map_err(|error| error.to_string())?;
    let text = result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|content| content.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    if result.is_error.unwrap_or(false) {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|error| format!("{error}: {text}"))
}

pub async fn execute_and_wait(
    client: &Peer<RoleClient>,
    tool: &str,
    parameters: &Value,
) -> DataJobRecord {
    let started = call_tool(client, tool, parameters.clone()).await.unwrap();
    let id = started["task_id"].as_str().unwrap();
    assert_eq!(parameters["plan_id"], id);
    let record = wait_for_task(client, id).await;
    assert!(record.status.is_success(), "{record:?}");
    record
}

pub async fn wait_for_task(client: &Peer<RoleClient>, id: &str) -> DataJobRecord {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let task = call_tool(client, "get_data_task", json!({"id":id}))
                .await
                .unwrap();
            let record: DataJobRecord = serde_json::from_value(task).unwrap();
            if record.status.is_terminal() {
                break record;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("data task did not complete")
}
