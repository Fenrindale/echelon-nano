use echelon_core::{
    context, execution, knowledge, maintenance,
    policy::{Claims, Role},
    protocol, unix_time, work, workspace,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use uuid::Uuid;

fn actor(tenant: Uuid, task: Uuid, role: Role) -> Claims {
    Claims {
        iss: "echelon-nano".into(),
        aud: "echelon-core".into(),
        sub: "synthetic-verification".into(),
        role,
        tenant_id: tenant,
        task_id: task,
        work_order_id: None,
        targets: vec![],
        iat: unix_time(),
        exp: unix_time() + 900,
        jti: Uuid::new_v4(),
    }
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn handoff_pins_only_owned_selected_inputs_and_nul_views_survive_jsonb() {
    use echelon_core::continuity;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    let run = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned handoff fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    for id in [task, other] {
        sqlx::query("INSERT INTO tasks(id,tenant_id,goal,contract) VALUES($1,$2,'Owned handoff','{\"max_work_orders\":0,\"allowed_tools\":[\"artifact.write\"]}')").bind(id).bind(tenant).execute(&pool).await.unwrap();
    }
    let handler = actor(tenant, task, Role::Handler);
    let first=work::delegate(&pool,&handler,&json!({"target":"owned:handoff","objective":"Create original","expected_output":"Original evidence"})).await.unwrap();
    let first_id: Uuid = serde_json::from_value(first["work_order_id"].clone()).unwrap();
    let mut agent = actor(tenant, task, Role::Agent);
    agent.work_order_id = Some(first_id);
    let large_body = "Owned generated evidence. ".repeat(80_000);
    let large_input =
        json!({"request_id":Uuid::new_v4(),"name":"large-ledger.txt","content":large_body});
    let large = workspace::put_artifact(&pool, &agent, &large_input, false)
        .await
        .unwrap();
    let large_id: Uuid = serde_json::from_value(large["artifact"]["id"].clone()).unwrap();
    assert!(large["artifact"]["bytes"].as_u64().unwrap() > 1048576);
    assert_eq!(
        large["artifact"]["sha256"],
        workspace::digest(large_body.as_bytes())
    );
    assert_eq!(
        workspace::artifact(&pool, &agent, large_id).await.unwrap()["content"],
        large_body
    );
    assert_eq!(
        workspace::put_artifact(&pool, &agent, &large_input, false)
            .await
            .unwrap()["artifact"]["id"],
        large["artifact"]["id"]
    );
    assert!(
        sqlx::query("UPDATE artifacts SET body='changed' WHERE id=$1")
            .bind(large_id)
            .execute(&pool)
            .await
            .is_err()
    );
    assert_eq!(
        workspace::put_artifact(
            &pool,
            &handler,
            &json!({"request_id":Uuid::new_v4(),"name":"large-upload.txt","content":large_body}),
            true
        )
        .await
        .unwrap_err()
        .code,
        "artifact_budget_exceeded"
    );
    let body = json!({"event":{"command":"prefix\0suffix","literal":"\\u0000"}}).to_string();
    let file=workspace::put_artifact(&pool,&agent,&json!({"request_id":Uuid::new_v4(),"name":"evidence.json","media_type":"application/json","content":body}),false).await.unwrap();
    let file_id: Uuid = serde_json::from_value(file["artifact"]["id"].clone()).unwrap();
    let untouched=workspace::put_artifact(&pool,&agent,&json!({"request_id":Uuid::new_v4(),"name":"unselected.txt","media_type":"text/plain","content":"Unselected source"}),false).await.unwrap();
    let hidden: Uuid = serde_json::from_value(untouched["artifact"]["id"].clone()).unwrap();
    sqlx::query("INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status) VALUES($1,$2,$3,$4,'{}','{}','paused')").bind(run).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    let original = json!({"ok":true,"result":{"cursor":"PINNED_CURSOR"}});
    sqlx::query("INSERT INTO execution_actions(run_id,call_id,request,outcome) VALUES($1,'original','{\"tool\":\"mcp.call\"}',$2)").bind(run).bind(&original).execute(&pool).await.unwrap();
    continuity::model_output(
        &pool,
        run,
        "original",
        Role::Agent,
        Some(first_id),
        &original,
        2000,
    )
    .await
    .unwrap();
    let output_id = workspace::effect_key(run, "output:original");
    let request = json!({"request_id":Uuid::new_v4(),"target":"owned:handoff","objective":format!("Reuse file {file_id} and output {output_id}"),"expected_output":"Continue without business replay"});
    let second = work::delegate(&pool, &handler, &request).await.unwrap();
    let second_id: Uuid = serde_json::from_value(second["work_order_id"].clone()).unwrap();
    assert_eq!(
        work::delegate(&pool, &handler, &request).await.unwrap()["work_order_id"],
        second["work_order_id"]
    );
    agent.work_order_id = Some(second_id);
    assert!(
        echelon_core::broker::order_policy(&pool, &agent)
            .await
            .unwrap()
            .input_artifacts
            .contains(&file_id)
    );
    assert!(workspace::artifact(&pool, &agent, hidden).await.is_err());
    let read = workspace::read_artifact(
        &pool,
        &agent,
        &json!({"artifact_id":file_id,"format":"json","pointer":"/event/command"}),
    )
    .await
    .unwrap();
    assert_eq!(read["encoding"], "json_escaped");
    let decoded: Value = serde_json::from_str(read["json"].as_str().unwrap()).unwrap();
    assert_eq!(decoded["value"], "prefix\0suffix");
    sqlx::query("INSERT INTO execution_actions(run_id,call_id,request,outcome) VALUES($1,'nul-view','{}',$2)").bind(run).bind(json!({"ok":true,"result":read})).execute(&pool).await.unwrap();
    let q = json!({"id":output_id,"pointer":"/result/cursor"});
    assert_eq!(
        continuity::read_output(&pool, run, &agent, &q)
            .await
            .unwrap()["value"],
        "PINNED_CURSOR"
    );
    let index = continuity::read_output(&pool, run, &agent, &json!({"op":"list"}))
        .await
        .unwrap();
    assert_eq!(index["outputs"][0]["id"], json!(output_id));
    let sibling=work::delegate(&pool,&handler,&json!({"target":"owned:handoff","objective":"Independent work","expected_output":"No previous grants"})).await.unwrap();
    agent.work_order_id = Some(serde_json::from_value(sibling["work_order_id"].clone()).unwrap());
    assert!(workspace::artifact(&pool, &agent, file_id).await.is_err());
    assert!(
        continuity::read_output(&pool, run, &agent, &q)
            .await
            .is_err()
    );
    let foreign = actor(tenant, other, Role::Handler);
    assert_eq!(
        work::delegate(
            &pool,
            &foreign,
            &json!({"target":"owned:handoff","input_artifacts":[file_id]})
        )
        .await
        .unwrap_err()
        .code,
        "handoff_artifact_scope_denied"
    );
    assert_eq!(
        work::delegate(
            &pool,
            &foreign,
            &json!({"target":"owned:handoff","input_outputs":[output_id]})
        )
        .await
        .unwrap_err()
        .code,
        "handoff_output_scope_denied"
    );
    let handler_output = json!({"ok":true,"result":{"private_plan":"Handler only"}});
    sqlx::query("INSERT INTO execution_actions(run_id,call_id,request,outcome) VALUES($1,'handler','{}',$2)").bind(run).bind(&handler_output).execute(&pool).await.unwrap();
    continuity::model_output(
        &pool,
        run,
        "handler",
        Role::Handler,
        None,
        &handler_output,
        2000,
    )
    .await
    .unwrap();
    assert!(work::delegate(&pool,&handler,&json!({"target":"owned:handoff","input_outputs":[workspace::effect_key(run,"output:handler")]})).await.is_err());
    assert_eq!(
        workspace::artifact(&pool, &handler, file_id).await.unwrap()["content"],
        body
    );
    let denied = Uuid::new_v4();
    let source_order = Uuid::new_v4();
    sqlx::query("INSERT INTO knowledge_items(id,tenant_id,category,title,external_model_allowed) VALUES($1,$2,'data','Owned restricted source',false)").bind(denied).bind(tenant).execute(&pool).await.unwrap();
    let contract = json!({"handoff_artifacts":[{"source_policies":[{"item_id":denied}]}],"parameters":{"item_id":"not-a-uuid"}});
    sqlx::query("INSERT INTO work_orders(id,tenant_id,task_id,target,contract) VALUES($1,$2,$3,'owned:handoff',$4)").bind(source_order).bind(tenant).bind(task).bind(contract).execute(&pool).await.unwrap();
    agent.work_order_id = Some(source_order);
    let restricted=workspace::put_artifact(&pool,&agent,&json!({"request_id":Uuid::new_v4(),"name":"restricted.txt","media_type":"text/plain","content":"Owned restricted derivation"}),false).await.unwrap();
    assert_eq!(
        work::delegate(
            &pool,
            &handler,
            &json!({"target":"owned:handoff","input_artifacts":[restricted["artifact"]["id"]]})
        )
        .await
        .unwrap_err()
        .code,
        "external_model_policy_denied"
    );
    assert!(
        sqlx::query("UPDATE work_orders SET contract='{}' WHERE id=$1")
            .bind(second_id)
            .execute(&pool)
            .await
            .is_err()
    );
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn context_outputs_are_scoped_immutable_and_queryable_after_restart() {
    use echelon_core::continuity;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    let run = Uuid::new_v4();
    let order = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned context continuity fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    for id in [task, other] {
        sqlx::query("INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Owned context source')")
            .bind(id)
            .bind(tenant)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO work_orders(id,tenant_id,task_id,target) VALUES($1,$2,$3,'owned:context')",
    )
    .bind(order)
    .bind(tenant)
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status) VALUES($1,$2,$3,$4,'{}','{}','paused')").bind(run).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    let output = json!({"ok":true,"result":{"items":(0..5000).map(|i|json!({"id":i,"text":"Owned evidence ".repeat(8)})).collect::<Vec<_>>()}});
    let hash = workspace::digest(output.to_string().as_bytes());
    sqlx::query(
        "INSERT INTO execution_actions(run_id,call_id,request,outcome) VALUES($1,'large','{}',$2)",
    )
    .bind(run)
    .bind(&output)
    .execute(&pool)
    .await
    .unwrap();
    let view =
        continuity::model_output(&pool, run, "large", Role::Agent, Some(order), &output, 2000)
            .await
            .unwrap();
    assert_eq!(view["abbreviated"], true);
    let id: Uuid = serde_json::from_value(view["full_output"]["id"].clone()).unwrap();
    let mut agent = actor(tenant, task, Role::Agent);
    agent.work_order_id = Some(order);
    let query = json!({"id":id,"pointer":"/result/items","format":"json","offset":4990,"limit":10});
    let page = continuity::read_output(&pool, run, &agent, &query)
        .await
        .unwrap();
    assert_eq!(page["value"][0]["id"], 4990);
    assert_eq!(page["total_items"], 5000);
    assert_eq!(page["source"]["sha256"], hash);
    assert!(
        continuity::read_output(&pool, run, &actor(tenant, task, Role::Handler), &query)
            .await
            .is_ok()
    );
    for role in [Role::Analyst, Role::Master] {
        assert!(
            continuity::read_output(&pool, run, &actor(tenant, task, role), &query)
                .await
                .is_err()
        );
    }
    agent.work_order_id = Some(Uuid::new_v4());
    assert!(
        continuity::read_output(&pool, run, &agent, &query)
            .await
            .is_err()
    );
    let mut foreign = actor(tenant, other, Role::Handler);
    assert!(
        continuity::read_output(&pool, run, &foreign, &query)
            .await
            .is_err()
    );
    foreign.tenant_id = Uuid::new_v4();
    assert!(
        continuity::read_output(&pool, run, &foreign, &query)
            .await
            .is_err()
    );
    assert!(
        continuity::read_output(
            &pool,
            Uuid::new_v4(),
            &actor(tenant, task, Role::Handler),
            &query
        )
        .await
        .is_err()
    );
    assert!(
        sqlx::query("UPDATE execution_output_refs SET sha256='tampered' WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .is_err()
    );
    let summary = Uuid::new_v4();
    sqlx::query("INSERT INTO execution_context_summaries(id,run_id,session_key,source_sha256,summary) VALUES($1,$2,'agent:owned','owned','{\"summary\":\"Continue page 13; goal and confirmed write unchanged\"}')").bind(summary).bind(run).execute(&pool).await.unwrap();
    assert!(
        sqlx::query("DELETE FROM execution_context_summaries WHERE id=$1")
            .bind(summary)
            .execute(&pool)
            .await
            .is_err()
    );
    let replay =
        continuity::model_output(&pool, run, "large", Role::Agent, Some(order), &output, 2000)
            .await
            .unwrap();
    assert_eq!(replay["full_output"], view["full_output"]);
    assert_eq!(
        sqlx::query_scalar::<_, Value>(
            "SELECT outcome FROM execution_actions WHERE run_id=$1 AND call_id='large'"
        )
        .bind(run)
        .fetch_one(&pool)
        .await
        .unwrap(),
        output
    );
    let handler_output = json!({"ok":true,"result":{"private_plan":"Handler scope, never Agent"}});
    sqlx::query("INSERT INTO execution_actions(run_id,call_id,request,outcome) VALUES($1,'handler','{}',$2)").bind(run).bind(&handler_output).execute(&pool).await.unwrap();
    continuity::model_output(
        &pool,
        run,
        "handler",
        Role::Handler,
        None,
        &handler_output,
        1000,
    )
    .await
    .unwrap();
    agent.work_order_id = Some(order);
    let agent_index = continuity::read_output(&pool, run, &agent, &json!({"op":"list"}))
        .await
        .unwrap();
    assert_eq!(agent_index["outputs"].as_array().unwrap().len(), 1);
    assert_eq!(agent_index["outputs"][0]["id"], id.to_string());
    let handler_index = continuity::read_output(
        &pool,
        run,
        &actor(tenant, task, Role::Handler),
        &json!({"op":"list"}),
    )
    .await
    .unwrap();
    assert_eq!(handler_index["outputs"].as_array().unwrap().len(), 2);
    assert!(
        continuity::read_output(
            &pool,
            run,
            &agent,
            &json!({"id":workspace::effect_key(run,"output:handler")})
        )
        .await
        .is_err()
    );
    let body =
        json!({"content":[{"text":json!({"items":[{"id":"last-owned-record"}]}).to_string()}]})
            .to_string();
    let written=workspace::put_artifact(&pool,&agent,&json!({"request_id":Uuid::new_v4(),"name":"owned-large.json","media_type":"application/json","content":body}),false).await.unwrap();
    let artifact = written["artifact"]["id"].clone();
    let selected=workspace::read_artifact(&pool,&agent,&json!({"artifact_id":artifact,"format":"json","pointer":"/content/0/text/items","limit":300000})).await.unwrap();
    assert_eq!(selected["value"][0]["id"], "last-owned-record");
    assert_eq!(selected["original_preserved"], true);
    agent.work_order_id = Some(Uuid::new_v4());
    assert!(
        workspace::read_artifact(
            &pool,
            &agent,
            &json!({"artifact_id":artifact,"format":"json"})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn mcp_preparation_receipts_are_immutable_and_do_not_promote_failed_evidence() {
    use echelon_core::harness::{self, Evidence};
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    let server = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned MCP preparation fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    for id in [task, other] {
        sqlx::query(
            "INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Owned MCP preparation evidence')",
        )
        .bind(id)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO mcp_servers(id,tenant_id,name,spec) VALUES($1,$2,'Owned preparation server','{}')").bind(server).bind(tenant).execute(&pool).await.unwrap();
    for status in ["ready", "failed"] {
        let key = Uuid::new_v4();
        sqlx::query("INSERT INTO mcp_preparations(tenant_id,task_id,request_key,request_hash,request,server_id,server_version,reused) VALUES($1,$2,$3,'owned','{}',$4,1,false)")
            .bind(tenant).bind(task).bind(key).bind(server).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO mcp_preparation_results(tenant_id,task_id,request_key,result) VALUES($1,$2,$3,$4)")
            .bind(tenant).bind(task).bind(key).bind(json!({"source":"server.mcp_preparation","status":status})).execute(&pool).await.unwrap();
        let evidence = Evidence {
            kind: "receipt".into(),
            id: key,
        };
        assert_eq!(
            harness::validate_evidence(&pool, tenant, task, &evidence, true)
                .await
                .is_ok(),
            status == "ready"
        );
        assert_eq!(
            harness::validate_evidence(&pool, tenant, task, &evidence, false)
                .await
                .is_ok(),
            status == "failed"
        );
        assert!(
            harness::validate_evidence(&pool, tenant, other, &evidence, true)
                .await
                .is_err()
        );
        assert!(
            harness::validate_evidence(&pool, Uuid::new_v4(), task, &evidence, true)
                .await
                .is_err()
        );
        for sql in [
            "UPDATE mcp_preparations SET request_hash='changed' WHERE request_key=$1",
            "DELETE FROM mcp_preparations WHERE request_key=$1",
            "UPDATE mcp_preparation_results SET result='{}' WHERE request_key=$1",
            "DELETE FROM mcp_preparation_results WHERE request_key=$1",
        ] {
            assert!(sqlx::query(sql).bind(key).execute(&pool).await.is_err());
        }
    }
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn task_harness_has_unlimited_orders_and_owned_evidence_with_immutable_history() {
    use echelon_core::harness::{self, Evidence};
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned harness fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    for t in [task, other] {
        sqlx::query("INSERT INTO tasks(id,tenant_id,goal,contract) VALUES($1,$2,'Owned harness verification','{\"max_work_orders\":0,\"allowed_tools\":[\"shell.exec\"]}')").bind(t).bind(tenant).execute(&pool).await.unwrap();
    }
    let handler = actor(tenant, task, Role::Handler);
    let mut last = Uuid::nil();
    for n in 0..12 {
        let order=work::delegate(&pool,&handler,&json!({"request_id":Uuid::new_v4(),"target":"owned:harness","objective":format!("Owned attempt {n}"),"expected_output":"Owned result"})).await.unwrap();
        last = serde_json::from_value(order["work_order_id"].clone()).unwrap();
    }
    assert_ne!(last, Uuid::nil());
    let receipt = Uuid::new_v4();
    sqlx::query("INSERT INTO tool_receipts(tenant_id,task_id,work_order_id,request_key,request_hash,tool,status,result) VALUES($1,$2,$3,$4,'owned-hash','shell.exec','completed','{\"exit_code\":1,\"timed_out\":false}')").bind(tenant).bind(task).bind(last).bind(receipt).execute(&pool).await.unwrap();
    let evidence = Evidence {
        kind: "receipt".into(),
        id: receipt,
    };
    assert!(
        harness::validate_evidence(&pool, tenant, task, &evidence, true)
            .await
            .is_err()
    );
    harness::validate_evidence(&pool, tenant, task, &evidence, false)
        .await
        .unwrap();
    assert!(
        harness::validate_evidence(&pool, tenant, other, &evidence, false)
            .await
            .is_err()
    );
    let job = Uuid::new_v4();
    sqlx::query("INSERT INTO worker_job_bindings(id,tenant_id,task_id,work_order_id,request_hash) VALUES($1,$2,$3,$4,'owned-job')").bind(job).bind(tenant).bind(task).bind(last).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO worker_job_results(id,result) VALUES($1,'{\"status\":\"completed\"}')",
    )
    .bind(job)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        sqlx::query("UPDATE worker_job_results SET result='{}' WHERE id=$1")
            .bind(job)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM worker_job_bindings WHERE id=$1")
            .bind(job)
            .execute(&pool)
            .await
            .is_err()
    );
    let run = Uuid::new_v4();
    sqlx::query("INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status) VALUES($1,$2,$3,$4,'{}','{}','paused')").bind(run).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO execution_context_archives(run_id,role,phase,round,history,sha256) VALUES($1,'handler','delegate',0,'[]','owned-archive')").bind(run).execute(&pool).await.unwrap();
    assert!(
        sqlx::query("UPDATE execution_context_archives SET history='{}' WHERE run_id=$1")
            .bind(run)
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::query("UPDATE tasks SET contract='{\"max_work_orders\":12}' WHERE id=$1")
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        work::delegate(&pool, &handler, &json!({"target":"owned:harness"}))
            .await
            .unwrap_err()
            .code,
        "work_order_budget_exceeded"
    );
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn task_observability_spans_jobs_pins_versions_and_pages_without_role_or_tenant_leaks() {
    use echelon_core::observability::{self, Page, SessionQuery};
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    for t in [tenant, foreign] {
        sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned observation fixture')")
            .bind(t)
            .execute(&pool)
            .await
            .unwrap();
    }
    for (t, id, goal) in [
        (tenant, task, "Owned observable work"),
        (foreign, other, "foreign-goal-marker"),
    ] {
        sqlx::query("INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,$3)")
            .bind(id)
            .bind(t)
            .bind(goal)
            .execute(&pool)
            .await
            .unwrap();
    }
    let run = Uuid::new_v4();
    let job = Uuid::new_v4();
    let review = Uuid::new_v4();
    let order = Uuid::new_v4();
    sqlx::query("INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status) VALUES($1,$2,$3,$4,'{}','{\"phase\":\"done\",\"history\":[\"private-history-marker\"]}','completed')").bind(run).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO execution_actions(run_id,call_id,request,outcome) VALUES($1,'owned-call',$2,$3)").bind(run).bind(json!({"tool":"artifact.write","input":{"name":"owned.md","access_token":"owned-secret-check"}})).bind(json!({"ok":false,"error":{"code":"owned_failure"}})).execute(&pool).await.unwrap();
    // More than the previous 250-event window, with identical timestamps and a separate role.
    sqlx::query("INSERT INTO execution_events(run_id,role,kind,details) SELECT $1,'agent','tool.failed','{\"call_id\":\"owned-call\",\"tool\":\"artifact.write\"}' FROM generate_series(1,262)").bind(run).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO execution_events(run_id,role,kind,details) VALUES($1,'handler','model.started','{}')").bind(run).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_ingestion_jobs(id,tenant_id,task_id,request_key,goal,source_manifest,status,total_units) VALUES($1,$2,$3,$4,'Owned body job','{}','running',1)").bind(job).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_ingestion_units(job_id,ordinal,source_id,locator,metadata,payload,input_sha256,sanitized_sha256,state) VALUES($1,0,'owned-source','message 1','{}','[]','fixed-input','fixed-safe',$2)").bind(job).bind(json!({"extraction":{"candidates":[{"claim":"owned-body-output"}]},"proposals":[{"document":{"title":"owned-handler-output"}}],"published":{"0":{"reason":"owned-analyst-output"}},"responses":{"private":"private-envelope-marker"}})).execute(&pool).await.unwrap();
    for role in ["agent", "handler", "analyst"] {
        sqlx::query("INSERT INTO knowledge_ingestion_events(job_id,ordinal,actor_role,kind,details) VALUES($1,0,$2,'model.completed','{\"usage\":{\"total_tokens\":123}}')").bind(job).bind(role).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO knowledge_retention_jobs(id,tenant_id,task_id,request_key,connection_id,model,status) VALUES($1,$2,$3,$4,'owned-synthetic','owned-model','completed')").bind(review).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_retention_units(job_id,ordinal,snapshot,response,result) VALUES($1,0,'{}','{\"reason\":\"owned-review-output\"}','{\"scope\":\"task\"}')").bind(review).execute(&pool).await.unwrap();
    let item = Uuid::new_v4();
    let request = Uuid::new_v4();
    let pack = Uuid::new_v4();
    sqlx::query("INSERT INTO knowledge_items(id,tenant_id,category,title,version,retention_scope) VALUES($1,$2,'info','Owned negative rule',2,'task')").bind(item).bind(tenant).execute(&pool).await.unwrap();
    for v in [1, 2] {
        sqlx::query("INSERT INTO knowledge_revisions(tenant_id,item_id,version,document,actor_role,reason) VALUES($1,$2,$3,$4,'analyst','Owned fixed historical rule')").bind(tenant).bind(item).bind(v).bind(json!({"title":format!("Owned rule version {v}"),"category":"info","truth_state":"refuted","outcome":"failed"})).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO context_requests(id,tenant_id,task_id,request_key,requested_by,goal_snapshot,criteria) VALUES($1,$2,$3,$4,$5,'Owned goal','{}')").bind(request).bind(tenant).bind(task).bind(Uuid::new_v4()).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO context_packs(id,tenant_id,task_id,context_request_id,created_by,manifest) VALUES($1,$2,$3,$4,$5,'{}')").bind(pack).bind(tenant).bind(task).bind(request).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO context_pack_refs(id,tenant_id,task_id,pack_id,item_id,version,document_sha256) VALUES($1,$2,$3,$4,$5,1,'owned-fixed-hash')").bind(Uuid::new_v4()).bind(tenant).bind(task).bind(pack).bind(item).execute(&pool).await.unwrap();
    let protocol = Uuid::new_v4();
    sqlx::query("INSERT INTO protocols(id,tenant_id,version,codename,description,status) VALUES($1,$2,2,'owned-observation','Owned protocol fixture','active')").bind(protocol).bind(tenant).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO protocol_revisions(tenant_id,protocol_id,version,document,actor_task_id,reason) VALUES($1,$2,1,'{\"codename\":\"owned-observation\",\"status\":\"active\"}',$3,'Owned pinned procedure')").bind(tenant).bind(protocol).bind(task).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO protocol_members(tenant_id,protocol_id,protocol_version,item_id,item_version,required) VALUES($1,$2,1,$3,1,true)").bind(tenant).bind(protocol).bind(item).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO work_orders(id,tenant_id,task_id,target,contract) VALUES($1,$2,$3,'owned:observation',$4)").bind(order).bind(tenant).bind(task).bind(json!({"objective":"Owned observation work","references":[{"pack_id":pack}],"protocol":{"id":protocol,"version":1}})).execute(&pool).await.unwrap();
    let page = Page {
        tenant_id: tenant,
        limit: Some(100),
        ..Page::default()
    };
    let graph = observability::path_data(&pool, task, &page).await.unwrap();
    assert!(
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == format!("knowledge:{item}:1")
                && n["detail"]["version"] == 1
                && n["status"] == "refuted")
    );
    assert!(!graph.to_string().contains(&format!("knowledge:{item}:2")));
    assert!(
        graph["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["source"] == format!("knowledge:{item}:1")
                && e["target"] == format!("pack:{pack}")
                && e["relation"] == "pins")
    );
    assert!(!graph.to_string().contains("private-history-marker"));
    assert!(
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == format!("protocol:{protocol}:1"))
    );
    let lanes = observability::sessions_data(&pool, task, &page)
        .await
        .unwrap();
    assert_eq!(
        lanes["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["source"] == "ingestion")
            .count(),
        3
    );
    assert!(
        lanes["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["source"] == "retention")
    );
    let mut q = SessionQuery {
        tenant_id: tenant,
        source: "execution".into(),
        source_id: run,
        role: "agent".into(),
        before: None,
        limit: Some(100),
        ordinal: None,
    };
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let p = observability::session_data(&pool, task, &q).await.unwrap();
        assert!(!p.to_string().contains("owned-secret-check"));
        for e in p["events"].as_array().unwrap() {
            assert_eq!(e["kind"], "tool.failed");
            assert_eq!(e["outcome"]["error"]["code"], "owned_failure");
            assert!(seen.insert(e["seq"].as_i64().unwrap()));
        }
        if p["has_more"] != true {
            break;
        }
        q.before = p["next_before"].as_i64();
    }
    assert_eq!(seen.len(), 262);
    q.source = "ingestion".into();
    q.source_id = job;
    q.before = None;
    q.ordinal = Some(0);
    let body = observability::session_data(&pool, task, &q).await.unwrap();
    assert!(body.to_string().contains("owned-body-output"));
    assert!(!body.to_string().contains("owned-handler-output"));
    assert!(!body.to_string().contains("private-envelope-marker"));
    q.source = "retention".into();
    q.source_id = review;
    q.role = "analyst".into();
    sqlx::query("INSERT INTO audit_records(tenant_id,task_id,actor_role,action,outcome,details) VALUES($1,$2,'analyst','knowledge.review_model','completed',$3)")
        .bind(foreign).bind(other).bind(json!({"job_id":review,"marker":"foreign-audit-marker"})).execute(&pool).await.unwrap();
    assert!(
        observability::session_data(&pool, task, &q)
            .await
            .unwrap()
            .to_string()
            .contains("owned-review-output")
    );
    assert!(
        !observability::session_data(&pool, task, &q)
            .await
            .unwrap()
            .to_string()
            .contains("foreign-audit-marker")
    );
    q.tenant_id = foreign;
    assert!(observability::session_data(&pool, task, &q).await.is_err());
    q.tenant_id = tenant;
    q.source_id = job;
    assert!(observability::session_data(&pool, other, &q).await.is_err());
    assert!(
        observability::path_data(
            &pool,
            task,
            &Page {
                tenant_id: foreign,
                ..Page::default()
            }
        )
        .await
        .is_err()
    );
    let focused = observability::path_data(
        &pool,
        task,
        &Page {
            tenant_id: tenant,
            focus: Some(format!("pack:{pack}")),
            ..Page::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(focused["items"].as_array().unwrap().len(), 1);
    assert!(
        focused["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["source"] == format!("pack:{pack}")
                && e["target"] == format!("order:{order}"))
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM knowledge_ingestion_jobs WHERE id=$1")
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap(),
        "running"
    );
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn body_ingestion_preserves_sources_checkpoints_and_role_owned_adoption() {
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let job = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned corpus fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Owned body analysis')")
        .bind(task)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO knowledge_ingestion_jobs(id,tenant_id,task_id,request_key,goal,source_manifest) VALUES($1,$2,$3,$4,'Read actual owned source','{}')").bind(job).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO knowledge_ingestion_units(job_id,ordinal,source_id,locator,metadata,payload,input_sha256,sanitized_sha256) VALUES($1,0,'owned-body','messages 0-1','{}','[]','raw-hash','sanitized-hash')").bind(job).execute(&pool).await.unwrap();
    assert!(
        sqlx::query("UPDATE knowledge_ingestion_units SET payload='[1]' WHERE job_id=$1")
            .bind(job)
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::query("UPDATE knowledge_ingestion_units SET state='{\"published\":{}}',status='done' WHERE job_id=$1").bind(job).execute(&pool).await.unwrap();
    assert!(
        sqlx::query("UPDATE knowledge_ingestion_units SET state='{}' WHERE job_id=$1")
            .bind(job)
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::query("INSERT INTO knowledge_ingestion_events(job_id,actor_role,kind,details) VALUES($1,'handler','owned-checkpoint','{}')").bind(job).execute(&pool).await.unwrap();
    assert!(
        sqlx::query("DELETE FROM knowledge_ingestion_events WHERE job_id=$1")
            .bind(job)
            .execute(&pool)
            .await
            .is_err()
    );
    let relayed:i64=sqlx::query_scalar("SELECT count(*) FROM activity_events WHERE task_id=$1 AND kind='ingestion.owned-checkpoint'").bind(task).fetch_one(&pool).await.unwrap();
    assert_eq!(relayed, 1);
    let document = json!({"category":"info","storage_mode":"excerpt","title":"Owned reusable deployment rule","content":"Preserve failed deployment evidence until an independent later build verifies recovery.","tags":["owned-body"],"sources":[{"uri":"https://example.com/owned-body","locator":"Owned fixture"}],"assessment":null});
    let input = json!({"op":"submit","request_id":Uuid::new_v4(),"document":document,"rationale":"Actual source-derived rule"});
    assert!(
        knowledge::submit(&pool, &actor(tenant, task, Role::Analyst), &input)
            .await
            .is_err()
    );
    let submitted = knowledge::submit(&pool, &actor(tenant, task, Role::Handler), &input)
        .await
        .unwrap();
    let decision = json!({"submission_id":submitted["submission"]["id"],"decision":"accept","reuse":fixture_reuse(&submitted["submission"]["document"]),"reason":"Grounded owned fixture"});
    assert!(
        knowledge::publish(&pool, &actor(tenant, task, Role::Agent), &decision)
            .await
            .is_err()
    );
    let adopted = knowledge::publish(&pool, &actor(tenant, task, Role::Analyst), &decision)
        .await
        .unwrap();
    assert_eq!(adopted["submission"]["status"], "accepted");
    sqlx::query("UPDATE knowledge_ingestion_jobs SET status='completed',result=$2 WHERE id=$1")
        .bind(job)
        .bind(json!({"receipt":adopted}))
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        sqlx::query("UPDATE knowledge_ingestion_jobs SET status='running' WHERE id=$1")
            .bind(job)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM knowledge_ingestion_jobs WHERE id=$1")
            .bind(job)
            .execute(&pool)
            .await
            .is_err()
    );
    let waiting = Uuid::new_v4();
    let checkpoint = json!({"responses":{"owned":"preserved"}});
    let inflight = json!({"phase":"owned_unknown_request"});
    sqlx::query("INSERT INTO knowledge_ingestion_jobs(id,tenant_id,task_id,request_key,goal,source_manifest,status,checkpoint,inflight) VALUES($1,$2,$3,$4,'Owned queued corpus','{}','queued',$5,$6)")
        .bind(waiting).bind(tenant).bind(task).bind(Uuid::new_v4()).bind(&checkpoint).bind(&inflight).execute(&pool).await.unwrap();
    echelon_core::ingestion::interrupt(&pool).await.unwrap();
    let stopped =
        sqlx::query("SELECT status,checkpoint,inflight FROM knowledge_ingestion_jobs WHERE id=$1")
            .bind(waiting)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stopped.get::<String, _>("status"), "interrupted");
    assert_eq!(stopped.get::<Value, _>("checkpoint"), checkpoint);
    assert_eq!(stopped.get::<Value, _>("inflight"), inflight);
    assert!(
        !echelon_core::ingestion::queued(&pool)
            .await
            .unwrap()
            .contains(&waiting)
    );
    echelon_core::ingestion::interrupt(&pool).await.unwrap();
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM knowledge_ingestion_events WHERE job_id=$1 AND kind='ingestion.interrupted'")
        .bind(waiting).fetch_one(&pool).await.unwrap(), 1);
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn credential_metadata_preserves_source_scope_and_append_only_checks() {
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    let artifact = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned credential schema fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    for id in [task, other] {
        sqlx::query(
            "INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Owned credential metadata test')",
        )
        .bind(id)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO artifacts(id,tenant_id,task_id,request_key,name,media_type,sha256,body) VALUES($1,$2,$3,$4,'owned.env','text/plain','owned-source-hash',$5)")
        .bind(artifact).bind(tenant).bind(task).bind(Uuid::new_v4()).bind(b"OWNED_TOKEN=fixture-only".as_slice()).execute(&pool).await.unwrap();
    let bundle = Uuid::new_v4();
    let insert = "INSERT INTO credential_bundles(id,tenant_id,source_task_id,source_artifact_id,source_sha256,name,entry_names,empty_names,vault_version) VALUES($1,$2,$3,$4,'owned-source-hash','owned.env','[\"OWNED_TOKEN\"]','[]',1)";
    assert!(
        sqlx::query(insert)
            .bind(bundle)
            .bind(tenant)
            .bind(other)
            .bind(artifact)
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::query(insert)
        .bind(bundle)
        .bind(tenant)
        .bind(task)
        .bind(artifact)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        sqlx::query("UPDATE credential_bundles SET vault_version=2 WHERE id=$1")
            .bind(bundle)
            .execute(&pool)
            .await
            .is_err()
    );
    let object = echelon_core::credential_objects::object_id(bundle, "OWNED_TOKEN");
    sqlx::query("INSERT INTO credential_objects(id,tenant_id,bundle_id,variable,namespace,is_secret,is_empty,vault_version) VALUES($1,$2,$3,'OWNED_TOKEN','OWNED',true,false,1)")
        .bind(object).bind(tenant).bind(bundle).execute(&pool).await.unwrap();
    let header = echelon_core::credential_objects::metadata(&pool, tenant, object)
        .await
        .unwrap();
    assert_eq!(header["version"], 1);
    assert_eq!(header["variable"], "OWNED_TOKEN");
    assert!(header["values_withheld"] == true && !header.to_string().contains("fixture-only"));
    assert!(
        echelon_core::credential_objects::metadata(&pool, Uuid::new_v4(), object)
            .await
            .is_err()
    );
    for statement in [
        "UPDATE credential_objects SET vault_version=2 WHERE id=$1",
        "DELETE FROM credential_objects WHERE id=$1",
    ] {
        assert!(
            sqlx::query(statement)
                .bind(object)
                .execute(&pool)
                .await
                .is_err()
        );
    }
    assert!(
        sqlx::query("TRUNCATE credential_objects CASCADE")
            .execute(&pool)
            .await
            .is_err()
    );
    let connector = Uuid::new_v4();
    let order = Uuid::new_v4();
    let check = Uuid::new_v4();
    sqlx::query("INSERT INTO credential_connectors(id,tenant_id,name,kind,base_url,token_variable) VALUES($1,$2,'Owned connector','gitlab','https://example.com','OWNED_TOKEN')").bind(connector).bind(tenant).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO work_orders(id,tenant_id,task_id,target) VALUES($1,$2,$3,'owned:credential-schema')").bind(order).bind(tenant).bind(task).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO credential_checks(id,tenant_id,task_id,work_order_id,bundle_id,connector_id,connector_version,result) VALUES($1,$2,$3,$4,$5,$6,1,'{\"status\":\"unverified\"}')").bind(check).bind(tenant).bind(task).bind(order).bind(bundle).bind(connector).execute(&pool).await.unwrap();
    assert!(
        sqlx::query("UPDATE credential_checks SET result='{}' WHERE id=$1")
            .bind(check)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM credential_checks WHERE id=$1")
            .bind(check)
            .execute(&pool)
            .await
            .is_err()
    );
    let visible: String =
        sqlx::query_scalar("SELECT to_jsonb(b)::text FROM credential_bundles b WHERE id=$1")
            .bind(bundle)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!visible.contains("fixture-only"));
    let local_check = Uuid::new_v4();
    let native_insert = "INSERT INTO task_credential_checks(id,tenant_id,task_id,work_order_id,bundle_id,binding_index,binding_sha256,result) VALUES($1,$2,$3,$4,$5,0,'owned-binding-fingerprint',$6)";
    let native_result = json!({"check_id":local_check,"bundle_id":bundle,"binding_index":0,"observation":{"status":"verified","authenticated":true}});
    assert!(
        sqlx::query(native_insert)
            .bind(local_check)
            .bind(tenant)
            .bind(other)
            .bind(order)
            .bind(bundle)
            .bind(&native_result)
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::query(native_insert)
        .bind(local_check)
        .bind(tenant)
        .bind(task)
        .bind(order)
        .bind(bundle)
        .bind(&native_result)
        .execute(&pool)
        .await
        .unwrap();
    for statement in [
        "UPDATE task_credential_checks SET result='{}' WHERE id=$1",
        "DELETE FROM task_credential_checks WHERE id=$1",
    ] {
        assert!(
            sqlx::query(statement)
                .bind(local_check)
                .execute(&pool)
                .await
                .is_err()
        );
    }
    assert!(
        sqlx::query("TRUNCATE task_credential_checks")
            .execute(&pool)
            .await
            .is_err()
    );
    let handler = workspace::actor(tenant, task, Role::Handler);
    let recorded = work::read(&pool, &handler, &json!({"work_order_id":order}))
        .await
        .unwrap();
    assert_eq!(
        recorded["tool_evidence"]["credential_checks"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(!recorded.to_string().contains("fixture-only"));
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn task_attachments_commit_together_and_keep_scoped_immutable_bytes() {
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let key = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned attachment verification')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    let files:Vec<workspace::ArtifactInput> = serde_json::from_value(json!([
        {"request_id":Uuid::new_v4(),"name":"자료.txt","content":"가😀나다"},
        {"request_id":Uuid::new_v4(),"name":"bytes.bin","media_type":"application/octet-stream","data_base64":"AP8="}
    ])).unwrap();
    let manifest = echelon_core::autonomy::attachment_manifest(&files).unwrap();
    let h = actor(tenant, task, Role::Handler);
    let mut ids = vec![];
    for commit in [false, true] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO tasks(id,tenant_id,goal,launch_key,launch_manifest) VALUES($1,$2,'Owned attachments',$3,$4)").bind(task).bind(tenant).bind(key).bind(&manifest).execute(&mut *tx).await.unwrap();
        ids.clear();
        for file in &files {
            let stored = workspace::put_artifact_tx(&mut tx, &h, &json!(file), true)
                .await
                .unwrap();
            ids.push(id(&stored["artifact"]["id"]));
        }
        let visible: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks WHERE id=$1)")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            !visible,
            "Partially uploaded Task was visible before commit"
        );
        if commit {
            tx.commit().await.unwrap();
        } else {
            tx.rollback().await.unwrap();
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM artifacts WHERE task_id=$1")
                    .bind(task)
                    .fetch_one(&pool)
                    .await
                    .unwrap(),
                0
            );
        }
    }
    let preview = workspace::read_artifact(
        &pool,
        &h,
        &json!({"artifact_id":ids[0],"offset":1,"limit":2}),
    )
    .await
    .unwrap();
    assert_eq!(preview["content"], "😀나");
    assert!(preview.get("data_base64").is_none());
    let bytes = workspace::read_artifact(&pool, &h, &json!({"artifact_id":ids[1],"limit":4000}))
        .await
        .unwrap();
    assert_eq!(bytes["text_readable"], false);
    assert_eq!(
        workspace::artifact(&pool, &h, ids[1]).await.unwrap()["data_base64"],
        "AP8="
    );
    assert!(
        workspace::read_artifact(
            &pool,
            &actor(tenant, Uuid::new_v4(), Role::Handler),
            &json!({"artifact_id":ids[0],"limit":4000})
        )
        .await
        .is_err()
    );
    for role in [Role::Analyst, Role::Master, Role::Agent] {
        assert!(
            workspace::read_artifact(
                &pool,
                &actor(tenant, task, role),
                &json!({"artifact_id":ids[0],"limit":4000})
            )
            .await
            .is_err()
        );
    }
    assert!(
        sqlx::query("UPDATE tasks SET launch_manifest='[]' WHERE id=$1")
            .bind(task)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE tasks SET goal='changed' WHERE id=$1")
            .bind(task)
            .execute(&pool)
            .await
            .is_err()
    );
    let replay = workspace::put_artifact(&pool, &h, &json!(files[0]), true)
        .await
        .unwrap();
    assert_eq!(id(&replay["artifact"]["id"]), ids[0]);
    assert_eq!(replay["replayed"], true);
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn beta_protocol_maintenance_artifacts_and_effect_history() {
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned beta fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    for t in [task, other] {
        sqlx::query("INSERT INTO tasks(id,tenant_id,goal,contract) VALUES($1,$2,'Synthetic beta task','{\"max_work_orders\":2,\"allowed_tools\":[\"artifact.write\"]}')").bind(t).bind(tenant).execute(&pool).await.unwrap();
    }
    let h = actor(tenant, task, Role::Handler);
    let a = actor(tenant, task, Role::Analyst);
    let m = actor(tenant, task, Role::Master);
    let file = workspace::put_artifact(
        &pool,
        &h,
        &json!({"request_id":Uuid::new_v4(),"name":"input.txt","content":"Owned input"}),
        true,
    )
    .await
    .unwrap();
    let file_id = id(&file["artifact"]["id"]);
    assert!(
        workspace::artifact(&pool, &actor(tenant, other, Role::Handler), file_id)
            .await
            .is_err()
    );
    assert!(
        workspace::put_artifact(
            &pool,
            &a,
            &json!({"request_id":Uuid::new_v4(),"name":"x","content":"forbidden"}),
            false
        )
        .await
        .is_err()
    );
    let first = accept(&pool, &a, &submit(&pool, &h, source(), None).await).await;
    let first_id = id(&first["submission"]["item_id"]);
    let second = accept(&pool, &a, &submit(&pool, &h, source(), None).await).await;
    let second_id = id(&second["submission"]["item_id"]);
    let duplicate = maintenance::optimize(&pool, &m, &json!({"op":"deduplicate"}))
        .await
        .unwrap();
    assert_eq!(duplicate["linked"].as_array().unwrap().len(), 1);
    let protocol_doc = json!({"codename":"알파","description":"Owned report procedure","references":[{"item_id":first_id,"version":1,"required":true}],"steps":["Read pinned evidence","Create report"],"completion_conditions":["Cited report exists"],"owner":"fixture","status":"candidate","source_tasks":[task]});
    let proposal=maintenance::propose(&pool,&m,&json!({"request_id":Uuid::new_v4(),"kind":"protocol","reason":"Repeated owned procedure","payload":{"protocol_id":null,"expected_version":null,"document":protocol_doc}})).await.unwrap();
    let proposal_id = id(&proposal["proposal_id"]);
    assert!(maintenance::propose(&pool, &a, &json!({})).await.is_err());
    let decision = maintenance::decide(
        &pool,
        maintenance::Decision {
            tenant_id: tenant,
            proposal_id,
            accept: true,
            reason: "Reviewed fixture".into(),
            activate_protocol: true,
        },
    )
    .await
    .unwrap();
    let protocol_id = id(&decision["decision"]["changes"][0]["protocol_id"]);
    let p = protocol::load(&pool, tenant, protocol_id, None)
        .await
        .unwrap();
    assert_eq!(p["document"]["status"], "active");
    assert_eq!(p["document"]["references"][0]["version"], 2);
    let cached = protocol::load(&pool, tenant, protocol_id, None)
        .await
        .unwrap();
    assert_eq!(cached["cache_hit"], true);
    assert_eq!(cached["cache_key"], p["cache_key"]);
    let tagged = get(&pool, &a, first_id).await;
    assert!(
        tagged["item"]["document"]["tags"]
            .as_array()
            .unwrap()
            .contains(&json!("프로토콜:알파"))
    );
    assert!(
        protocol::load(&pool, Uuid::new_v4(), protocol_id, None)
            .await
            .is_err()
    );
    let request=context::request(&pool,&h,&json!({"request_id":Uuid::new_v4(),"criteria":{"need":"Protocol direct load","protocol_id":protocol_id}})).await.unwrap();
    let delivered = context::curate(
        &pool,
        &a,
        &json!({"op":"deliver","request_id":request["request"]["id"],"selections":[]}),
    )
    .await
    .unwrap();
    assert_eq!(delivered["pack"]["selection_mode"], "protocol_direct");
    assert!(delivered["pack"]["reference_count"].as_u64().unwrap() > 0);
    let mut revised = tagged["item"]["document"].clone();
    revised["content"] = json!("Updated owned instruction");
    revised["storage_mode"] = json!("hybrid");
    accept(
        &pool,
        &a,
        &submit(&pool, &h, revised, Some((first_id, 2))).await,
    )
    .await;
    let changed = protocol::load(&pool, tenant, protocol_id, None)
        .await
        .unwrap();
    assert_eq!(changed["review_required"], true);
    assert_ne!(changed["cache_key"], p["cache_key"]);
    assert_eq!(changed["document"]["references"][0]["version"], 2);
    let merge=maintenance::propose(&pool,&m,&json!({"request_id":Uuid::new_v4(),"kind":"merge","reason":"Reviewed semantic merge","payload":{"bases":[{"item_id":first_id,"version":3},{"item_id":second_id,"version":1}],"replacements":[{"target_id":null,"document":source()}]}})).await.unwrap();
    let merge_id = id(&merge["proposal_id"]);
    let merged = maintenance::decide(
        &pool,
        maintenance::Decision {
            tenant_id: tenant,
            proposal_id: merge_id,
            accept: true,
            reason: "Approved merge".into(),
            activate_protocol: false,
        },
    )
    .await
    .unwrap();
    let merged_id = id(&merged["decision"]["changes"][0]["item_id"]);
    assert_eq!(
        get(&pool, &a, first_id).await["item"]["document"]["freshness"],
        "superseded"
    );
    assert_eq!(
        get(&pool, &a, merged_id).await["item"]["document"]["relations"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let split=maintenance::propose(&pool,&m,&json!({"request_id":Uuid::new_v4(),"kind":"split","reason":"Split reviewed concepts","payload":{"bases":[{"item_id":merged_id,"version":1}],"replacements":[{"target_id":null,"document":source()},{"target_id":null,"document":source()}]}})).await.unwrap();
    maintenance::decide(
        &pool,
        maintenance::Decision {
            tenant_id: tenant,
            proposal_id: id(&split["proposal_id"]),
            accept: true,
            reason: "Approved split".into(),
            activate_protocol: false,
        },
    )
    .await
    .unwrap();
    let verify=maintenance::propose(&pool,&m,&json!({"request_id":Uuid::new_v4(),"kind":"verification","reason":"Needs a separate work task","payload":{"item_id":first_id}})).await.unwrap();
    maintenance::decide(
        &pool,
        maintenance::Decision {
            tenant_id: tenant,
            proposal_id: id(&verify["proposal_id"]),
            accept: true,
            reason: "Queue review only".into(),
            activate_protocol: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM work_orders WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    let order_request = json!({"request_id":Uuid::new_v4(),"target":"owned:files","objective":"Follow the selected pinned protocol","expected_output":"Owned artifact","references":[{"pack_id":delivered["pack"]["id"],"ref_id":delivered["pack"]["knowledge"][0]["ref_id"]}],"protocol_parameters":{}});
    let wo = work::delegate(&pool, &h, &order_request).await.unwrap();
    let bound = work::read(&pool, &h, &json!({"work_order_id":wo["work_order_id"]}))
        .await
        .unwrap();
    assert_eq!(bound["contract"]["protocol"]["id"], json!(protocol_id));
    assert_eq!(bound["contract"]["protocol"]["version"], 1);
    assert_eq!(
        bound["contract"]["protocol"]["steps"][0],
        "Read pinned evidence"
    );
    let replay = work::delegate(&pool, &h, &order_request).await.unwrap();
    assert_eq!(wo["work_order_id"], replay["work_order_id"]);
    let mut agent = actor(tenant, task, Role::Agent);
    agent.work_order_id = Some(id(&wo["work_order_id"]));
    assert!(workspace::artifact(&pool, &agent, file_id).await.is_err());
    let output_input =
        json!({"request_id":Uuid::new_v4(),"name":"result.md","content":"Owned result"});
    let output = workspace::put_artifact(&pool, &agent, &output_input, false)
        .await
        .unwrap();
    assert_eq!(
        workspace::put_artifact(&pool, &agent, &output_input, false)
            .await
            .unwrap()["artifact"],
        output["artifact"]
    );
    let mut conflict = output_input.clone();
    conflict["content"] = json!("different");
    assert_eq!(
        workspace::put_artifact(&pool, &agent, &conflict, false)
            .await
            .unwrap_err()
            .code,
        "artifact_idempotency_conflict"
    );
    let private_task = actor(tenant, other, Role::Handler);
    sqlx::query(
        "UPDATE tasks SET contract=contract || '{\"model_access\":\"blocked\"}' WHERE id=$1",
    )
    .bind(other)
    .execute(&pool)
    .await
    .unwrap();
    let private = accept(
        &pool,
        &a,
        &submit(&pool, &private_task, source(), None).await,
    )
    .await;
    let private_id = id(&private["submission"]["item_id"]);
    let private_doc = get(&pool, &a, private_id).await;
    assert_eq!(
        private_doc["item"]["document"]["external_model_allowed"],
        false
    );
    let mut derived = source();
    derived["relations"] =
        json!([{"kind":"derived_from","target_id":private_id,"target_version":1}]);
    let derived = accept(&pool, &a, &submit(&pool, &h, derived, None).await).await;
    assert_eq!(
        get(&pool, &a, id(&derived["submission"]["item_id"])).await["item"]["document"]["external_model_allowed"],
        false
    );
    let mut restricted_doc = get(&pool, &a, first_id).await["item"]["document"].clone();
    restricted_doc["external_model_allowed"] = json!(false);
    accept(
        &pool,
        &a,
        &submit(&pool, &h, restricted_doc, Some((first_id, 4))).await,
    )
    .await;
    let revoked = protocol::load(&pool, tenant, protocol_id, None)
        .await
        .unwrap();
    assert_eq!(revoked["document"]["external_model_allowed"], false);
    assert_ne!(revoked["cache_key"], changed["cache_key"]);
    let private_proposal=maintenance::propose(&pool,&m,&json!({"request_id":Uuid::new_v4(),"kind":"revise","reason":"DO_NOT_TRANSMIT_PRIVATE_PROPOSAL","payload":{"bases":[{"item_id":first_id,"version":5}],"replacements":[{"target_id":first_id,"document":source()}]}})).await.unwrap();
    let listed = maintenance::list(&pool, tenant).await.unwrap();
    let pending = listed["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == private_proposal["proposal_id"])
        .unwrap();
    assert_eq!(pending["external_model_allowed"], false);
    let mut masked = pending.clone();
    execution::sanitize_for_model(&mut masked);
    assert!(
        !masked
            .to_string()
            .contains("DO_NOT_TRANSMIT_PRIVATE_PROPOSAL")
    );
    let fixture_run = Uuid::new_v4();
    sqlx::query("INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status) VALUES($1,$2,$3,$4,'{}','{}','paused')").bind(fixture_run).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO execution_actions(run_id,call_id,request) VALUES($1,'owned-call','{}')",
    )
    .bind(fixture_run)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE execution_actions SET outcome='{\"ok\":true}' WHERE run_id=$1")
        .bind(fixture_run)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        sqlx::query("UPDATE execution_actions SET outcome='{}' WHERE run_id=$1")
            .bind(fixture_run)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE execution_runs SET config='{\"untrusted\":true}' WHERE id=$1")
            .bind(fixture_run)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE work_orders SET target='different' WHERE id=$1")
            .bind(agent.work_order_id)
            .execute(&pool)
            .await
            .is_err()
    );
    let mut timed_doc = source();
    timed_doc["valid_until"] = json!(unix_time() + 3);
    let timed = accept(&pool, &a, &submit(&pool, &h, timed_doc, None).await).await;
    let timed_id = id(&timed["submission"]["item_id"]);
    let mut timed_protocol = protocol_doc.clone();
    timed_protocol["codename"] = json!("시계");
    timed_protocol["status"] = json!("active");
    timed_protocol["references"] = json!([{"item_id":timed_id,"version":1,"required":true}]);
    let mut timed_tx = pool.begin().await.unwrap();
    let written = protocol::write(
        &mut timed_tx,
        &m,
        None,
        None,
        serde_json::from_value(timed_protocol).unwrap(),
        "Owned deadline cache verification",
    )
    .await
    .unwrap();
    timed_tx.commit().await.unwrap();
    let timed_protocol_id = id(&written["protocol_id"]);
    let before_expiry = protocol::load(&pool, tenant, timed_protocol_id, None)
        .await
        .unwrap();
    assert_eq!(before_expiry["review_required"], false);
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let after_expiry = protocol::load(&pool, tenant, timed_protocol_id, None)
        .await
        .unwrap();
    assert_eq!(after_expiry["review_required"], true);
    assert_ne!(after_expiry["cache_key"], before_expiry["cache_key"]);
    let timed_item = get(&pool, &a, timed_id).await;
    assert_eq!(timed_item["effective_freshness"], "expired");
    assert_eq!(timed_item["item"]["document"]["freshness"], "current");
    assert_eq!(timed_item["item"]["version"], 2);
    for sql in [
        "DELETE FROM artifacts WHERE tenant_id=$1",
        "DELETE FROM protocol_revisions WHERE tenant_id=$1",
        "UPDATE maintenance_proposals SET payload='{}' WHERE tenant_id=$1",
        "DELETE FROM activity_events WHERE tenant_id=$1",
        "DELETE FROM task_inputs WHERE tenant_id=$1",
    ] {
        if sql.contains("task_inputs") {
            sqlx::query("INSERT INTO task_inputs(id,tenant_id,task_id,content) VALUES($1,$2,$3,'Owned note')").bind(Uuid::new_v4()).bind(tenant).bind(task).execute(&pool).await.unwrap();
        }
        assert!(
            sqlx::query(sql).bind(tenant).execute(&pool).await.is_err(),
            "{sql}"
        );
    }
    pool.close().await;
}
fn id(value: &Value) -> Uuid {
    Uuid::parse_str(value.as_str().unwrap()).unwrap()
}
fn source() -> Value {
    json!({"category":"data","title":"가상 기술문서 위치","storage_mode":"reference","sources":[{"uri":"https://example.com/manual","locator":"synthetic section"}],"tags":["시스템:예시","업무:검증"]})
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn work_orders_scope_results_and_interrupted_runs() {
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned execution verification')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    for id in [task, other] {
        sqlx::query("INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Synthetic work goal')")
            .bind(id)
            .bind(tenant)
            .execute(&pool)
            .await
            .unwrap();
    }
    let h = actor(tenant, task, Role::Handler);
    let a = actor(tenant, task, Role::Analyst);
    let submission = submit(&pool, &h, source(), None).await;
    let submission = accept(&pool, &a, &submission).await;
    let request=context::request(&pool,&h,&json!({"request_id":Uuid::new_v4(),"criteria":{"need":"Synthetic work","tags":["업무:검증"]}})).await.unwrap();
    let pack=context::curate(&pool,&a,&json!({"op":"deliver","request_id":request["request"]["id"],"selections":[{"item_id":submission["submission"]["item_id"],"version":1,"reason":"Registered evidence"}]})).await.unwrap();
    let reference =
        json!({"pack_id":pack["pack"]["id"],"ref_id":pack["pack"]["knowledge"][0]["ref_id"]});
    let contract = json!({"target":"synthetic:summary","objective":"Summarize supplied evidence","expected_output":"Cited summary","references":[reference]});
    assert_eq!(
        work::delegate(&pool, &a, &contract).await.unwrap_err().code,
        "role_denied"
    );
    assert!(
        work::delegate(&pool, &actor(tenant, other, Role::Handler), &contract)
            .await
            .is_err()
    );
    let order = work::delegate(&pool, &h, &contract).await.unwrap();
    let order_id = id(&order["work_order_id"]);
    let mut agent = actor(tenant, task, Role::Agent);
    agent.work_order_id = Some(order_id);
    agent.targets = vec!["synthetic:summary".into()];
    let receipt_id = Uuid::new_v4();
    sqlx::query("INSERT INTO tool_receipts(tenant_id,task_id,work_order_id,request_key,request_hash,tool,status,result) VALUES($1,$2,$3,$4,'owned-request-hash','shell.exec','completed',$5)")
        .bind(tenant).bind(task).bind(order_id).bind(receipt_id).bind(json!({"job_id":receipt_id,"exit_code":0,"timed_out":false,"replayed":true,"stdout":"x".repeat(2000),"execution":{"script":"printf OWNED","script_sha256":"owned-hash","outputs":[],"timeout_seconds":5}})).execute(&pool).await.unwrap();
    let receipt_view = work::read(
        &pool,
        &h,
        &json!({"work_order_id":order_id,"receipt_limit":1}),
    )
    .await
    .unwrap();
    assert_eq!(
        receipt_view["execution_receipts"][0]["request_id"],
        json!(receipt_id)
    );
    assert_eq!(
        receipt_view["execution_receipts"][0]["result"]["replayed"],
        true
    );
    assert_eq!(
        receipt_view["execution_receipts"][0]["result"]["stdout_truncated"],
        true
    );
    assert_eq!(
        receipt_view["execution_receipts"][0]["result"]["stdout"]
            .as_str()
            .unwrap()
            .len(),
        1024
    );
    assert_eq!(
        work::read(
            &pool,
            &h,
            &json!({"work_order_id":order_id,"receipt_limit":17})
        )
        .await
        .unwrap()["execution_receipts"],
        receipt_view["execution_receipts"]
    );
    assert_eq!(
        work::read(
            &pool,
            &h,
            &json!({"work_order_id":order_id,"receipt_offset":1})
        )
        .await
        .unwrap()["execution_receipts"],
        json!([])
    );
    let loaded = work::read(&pool, &agent, &json!({"work_order_id":order_id}))
        .await
        .unwrap();
    assert_eq!(
        loaded["contract"]["evidence"][0]["resolved"]["reference"]["version"],
        1
    );
    assert!(
        work::read(&pool, &agent, &json!({"work_order_id":Uuid::new_v4()}))
            .await
            .is_err()
    );
    assert!(
        work::read(
            &pool,
            &actor(tenant, other, Role::Handler),
            &json!({"work_order_id":order_id})
        )
        .await
        .is_err()
    );
    assert_eq!(
        work::complete(&pool, &h, &json!({}))
            .await
            .unwrap_err()
            .code,
        "role_denied"
    );
    assert_eq!(
        work::complete(
            &pool,
            &agent,
            &json!({"outcome":"completed","summary":"Missing evidence"})
        )
        .await
        .unwrap_err()
        .code,
        "work_evidence_required"
    );
    assert_eq!(work::complete(&pool,&agent,&json!({"outcome":"completed","summary":"Wrong evidence","evidence":[{"pack_id":Uuid::new_v4(),"ref_id":Uuid::new_v4()}]})).await.unwrap_err().code,"work_evidence_denied");
    let result = json!({"outcome":"completed","summary":"Cited synthetic source location","evidence":[reference],"limitations":["No external collection"]});
    let (left, right) = tokio::join!(
        work::complete(&pool, &agent, &result),
        work::complete(&pool, &agent, &result)
    );
    assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
    assert_eq!(
        work::read(&pool, &h, &json!({"work_order_id":order_id}))
            .await
            .unwrap()["result"],
        result
    );
    assert!(
        sqlx::query("UPDATE work_order_results SET result='{}' WHERE work_order_id=$1")
            .bind(order_id)
            .execute(&pool)
            .await
            .is_err()
    );
    let file_task = Uuid::new_v4();
    sqlx::query("INSERT INTO tasks(id,tenant_id,goal,contract) VALUES($1,$2,'Owned staged file workflow',$3)")
        .bind(file_task).bind(tenant).bind(json!({"kind":"work","output_format":"result.txt","allowed_tools":["artifact.write"],"max_work_orders":2})).execute(&pool).await.unwrap();
    let file_handler = actor(tenant, file_task, Role::Handler);
    let staged = json!({"target":"owned:staged","objective":"Observe before file creation","expected_output":"Partial observation, then file in a later Work Order","references":[]});
    let first = work::delegate(&pool, &file_handler, &staged).await.unwrap();
    let mut file_agent = actor(tenant, file_task, Role::Agent);
    file_agent.work_order_id = Some(id(&first["work_order_id"]));
    file_agent.targets = vec!["owned:staged".into()];
    assert_eq!(
        work::complete(
            &pool,
            &file_agent,
            &json!({"outcome":"completed","summary":"No file exists"})
        )
        .await
        .unwrap_err()
        .code,
        "work_artifact_required"
    );
    let partial = json!({"outcome":"partial","summary":"Objective observed; file not yet created","evidence":[],"limitations":["File creation and verification remain for Handler's next Work Order"]});
    work::complete(&pool, &file_agent, &partial).await.unwrap();
    assert_eq!(
        work::read(
            &pool,
            &file_handler,
            &json!({"work_order_id":first["work_order_id"]})
        )
        .await
        .unwrap()["result"],
        partial
    );
    let second = work::delegate(&pool, &file_handler, &staged).await.unwrap();
    assert_ne!(first["work_order_id"], second["work_order_id"]);
    let run = Uuid::new_v4();
    sqlx::query("INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status) VALUES($1,$2,$3,$4,'{}','{}','running')").bind(run).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    assert!(sqlx::query("INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status) VALUES($1,$2,$3,$4,'{}','{}','running')").bind(Uuid::new_v4()).bind(tenant).bind(task).bind(Uuid::new_v4()).execute(&pool).await.is_err());
    let queued = Uuid::new_v4();
    let queued_config = json!({"owned":"immutable queued config"});
    let queued_state = json!({"goal":"Preserve queued goal","pending":{"owned":"unknown decision must not replay"}});
    sqlx::query("INSERT INTO execution_runs(id,tenant_id,task_id,request_key,config,state,status,calls) VALUES($1,$2,$3,$4,$5,$6,'queued',7)")
        .bind(queued).bind(tenant).bind(file_task).bind(Uuid::new_v4()).bind(&queued_config).bind(&queued_state).execute(&pool).await.unwrap();
    execution::interrupt(&pool).await.unwrap();
    let stopped =
        sqlx::query("SELECT status,error_code,calls,config,state FROM execution_runs WHERE id=$1")
            .bind(queued)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stopped.get::<String, _>("status"), "interrupted");
    assert_eq!(stopped.get::<String, _>("error_code"), "server_restarted");
    assert_eq!(stopped.get::<i32, _>("calls"), 7);
    assert_eq!(stopped.get::<Value, _>("config"), queued_config);
    assert_eq!(stopped.get::<Value, _>("state"), queued_state);
    execution::interrupt(&pool).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM execution_events WHERE run_id=$1 AND kind='interrupted'"
        )
        .bind(queued)
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    let observed = execution::read(&pool, run).await.unwrap();
    assert_eq!(observed["status"], "interrupted");
    assert_eq!(observed["calls"], 0);
    assert!(
        sqlx::query("DELETE FROM execution_events WHERE run_id=$1")
            .bind(run)
            .execute(&pool)
            .await
            .is_err()
    );
}
async fn submit(pool: &PgPool, h: &Claims, document: Value, target: Option<(Uuid, i32)>) -> Value {
    knowledge::submit(pool,h,&json!({"op":"submit","request_id":Uuid::new_v4(),"document":document,"target_id":target.map(|t|t.0),"base_version":target.map(|t|t.1),"rationale":"Owned synthetic verification"})).await.unwrap()
}
fn fixture_reuse(document: &Value) -> Value {
    let anchor = document["content"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| document["sources"][0]["uri"].as_str().unwrap());
    json!({"applicable_when":"An independent owned verification Task needs this fixture specification", "decision_or_action":"Use this pinned synthetic specification to choose and verify the fixture action", "evidence":anchor})
}
fn acceptance(submission: &Value) -> Value {
    json!({"submission_id":submission["submission"]["id"],"decision":"accept","reuse":fixture_reuse(&submission["submission"]["document"]),"reason":"Submitted evidence selected for reuse"})
}
async fn accept(pool: &PgPool, a: &Claims, submission: &Value) -> Value {
    knowledge::publish(pool, a, &acceptance(submission))
        .await
        .unwrap()
}
async fn get(pool: &PgPool, a: &Claims, item: Uuid) -> Value {
    knowledge::read(pool, a, &json!({"op":"get","item_id":item}))
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn task_local_retention_excludes_new_contexts_and_preserves_delivered_references() {
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "echelon_verification"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Retention fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Retention fixture')")
        .bind(task)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    let h = actor(tenant, task, Role::Handler);
    let a = actor(tenant, task, Role::Analyst);
    let doc = json!({"category":"info","title":"Owned fixture rule","storage_mode":"excerpt","content":"When the fixture reports SMTP 535 before DATA, do not claim delivery or repeat unchanged AUTH.","sources":[{"uri":"https://example.com/fixture"}]});
    let sub = submit(&pool, &h, doc, None).await;
    let mut decision = acceptance(&sub);
    decision.as_object_mut().unwrap().remove("reuse");
    assert_eq!(
        knowledge::publish(&pool, &a, &decision)
            .await
            .unwrap_err()
            .code,
        "central_reuse_required"
    );
    let adopted = accept(&pool, &a, &sub).await;
    let item: Uuid = serde_json::from_value(adopted["submission"]["item_id"].clone()).unwrap();
    let req = context::request(
        &pool,
        &h,
        &json!({"request_id":Uuid::new_v4(),"criteria":{"need":"Owned fixture rule","query":"fixture"}}),
    )
    .await
    .unwrap();
    let pack = context::curate(&pool,&a,&json!({"op":"deliver","request_id":req["request"]["id"],"selections":[{"item_id":item,"version":1,"reason":"Owned rule"}],"gaps":[]})).await.unwrap();
    let pinned = pack["pack"]["knowledge"][0]["ref_id"].clone();
    let pack_id = pack["pack"]["id"].clone();
    let demote = json!({"request_id":Uuid::new_v4(),"item_id":item,"expected_version":1,"retention_scope":"task","reason":"Owned local placement test"});
    let receipt = knowledge::classify(&pool, &a, &demote).await.unwrap();
    assert_eq!(receipt["version"], 2);
    assert_eq!(
        knowledge::classify(&pool, &a, &demote).await.unwrap(),
        receipt
    );
    assert!(
        knowledge::read(&pool, &a, &json!({"op":"list"}))
            .await
            .unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        knowledge::read(
            &pool,
            &a,
            &json!({"op":"list","retention_scope":"task","source_task_id":task})
        )
        .await
        .unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let req2 = context::request(
        &pool,
        &h,
        &json!({"request_id":Uuid::new_v4(),"criteria":{"need":"Owned fixture rule","query":"fixture"}}),
    )
    .await
    .unwrap();
    assert!(context::curate(&pool,&a,&json!({"op":"deliver","request_id":req2["request"]["id"],"selections":[{"item_id":item,"version":1,"reason":"Must not reintroduce local through old revision"}],"gaps":[]})).await.is_err());
    let resolved = context::read(
        &pool,
        &h,
        &json!({"op":"resolve","pack_id":pack_id,"ref_id":pinned}),
    )
    .await
    .unwrap();
    assert_eq!(resolved["reference"]["version"], 1);
    assert_eq!(
        resolved["document"]["content"],
        sub["submission"]["document"]["content"]
    );
    let incident = submit(&pool,&h,json!({"category":"data","title":"Fixture Task status","storage_mode":"excerpt","content":"Task A briefly failed on Tuesday. This is only an incident log.","sources":[{"uri":"https://example.com/fixture-incident"}]}),None).await;
    let local = knowledge::publish(&pool,&a,&json!({"submission_id":incident["submission"]["id"],"decision":"local","reason":"Situation is useful only inside the source Task"})).await.unwrap();
    assert_eq!(local["submission"]["status"], "local");
    assert!(!local["submission"]["item_id"].is_null());
    assert!(
        knowledge::read(
            &pool,
            &h,
            &json!({"op":"list","retention_scope":"task","source_task_id":task})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn central_knowledge_transactions_and_history() {
    let url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL required for database verification");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let db: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        db, "echelon_verification",
        "Never run destructive fixture checks against a work database"
    );
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let other = Uuid::new_v4();
    let task = Uuid::new_v4();
    let later = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    for t in [tenant, other] {
        sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned verification')")
            .bind(t)
            .execute(&pool)
            .await
            .unwrap();
    }
    for (t, task) in [(tenant, task), (tenant, later), (other, foreign)] {
        sqlx::query("INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Synthetic fixture')")
            .bind(task)
            .bind(t)
            .execute(&pool)
            .await
            .unwrap();
    }
    let h = actor(tenant, task, Role::Handler);
    let a = actor(tenant, later, Role::Analyst);
    let other_a = actor(other, foreign, Role::Analyst);
    let later_h = actor(tenant, later, Role::Handler);

    let request = json!({"op":"submit","request_id":Uuid::new_v4(),"document":source(),"rationale":"Reusable reference, without copying the manual"});
    let queued = knowledge::submit(&pool, &h, &request).await.unwrap();
    assert_eq!(queued["submission"]["status"], "pending");
    let preview = knowledge::read(&pool, &a, &json!({"op":"submissions","status":"pending"}))
        .await
        .unwrap();
    assert_eq!(preview["submissions"][0]["title"], "가상 기술문서 위치");
    assert!(
        preview["submissions"][0].get("document").is_none(),
        "Queue listing must not load full submitted bodies"
    );
    assert!(
        knowledge::read(&pool, &a, &json!({})).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let replay = knowledge::submit(&pool, &h, &request).await.unwrap();
    assert_eq!(replay["submission"]["id"], queued["submission"]["id"]);
    assert_eq!(replay["replayed"], true);
    let mut changed = request.clone();
    changed["document"]["title"] = json!("Changed payload");
    assert_eq!(
        knowledge::submit(&pool, &h, &changed)
            .await
            .unwrap_err()
            .code,
        "submission_request_conflict"
    );
    assert_eq!(
        knowledge::publish(&pool, &h, &acceptance(&queued))
            .await
            .unwrap_err()
            .status
            .as_u16(),
        403
    );
    assert_eq!(
        knowledge::read(
            &pool,
            &other_a,
            &json!({"op":"submission","submission_id":queued["submission"]["id"]})
        )
        .await
        .unwrap_err()
        .status
        .as_u16(),
        404
    );
    assert_eq!(
        knowledge::submit(
            &pool,
            &later_h,
            &json!({"op":"status","submission_id":queued["submission"]["id"]})
        )
        .await
        .unwrap_err()
        .status
        .as_u16(),
        404
    );
    let adopted = accept(&pool, &a, &queued).await;
    let root = id(&adopted["submission"]["item_id"]);
    assert_eq!(adopted["submission"]["version"], 1);
    assert_eq!(
        knowledge::publish(&pool, &a, &acceptance(&queued))
            .await
            .unwrap()["replayed"],
        true
    );
    assert_eq!(
        get(&pool, &a, root).await["item"]["document"]["content"],
        ""
    );
    let mut injected = acceptance(&queued);
    injected["content"] = json!("Analyst must not invent source material");
    assert_eq!(
        knowledge::publish(&pool, &a, &injected)
            .await
            .unwrap_err()
            .code,
        "invalid_knowledge_input"
    );

    let info_doc = json!({"category":"info","title":"가상 운영 규칙","storage_mode":"excerpt","content":"A short synthetic rule.","tags":["업무:검증"],"relations":[{"kind":"derived_from","target_id":root,"target_version":1},{"kind":"depends_on","target_id":root,"target_version":1}]});
    let info_submission = submit(&pool, &h, info_doc, None).await;
    let info = id(&accept(&pool, &a, &info_submission).await["submission"]["item_id"]);
    let intel_doc = json!({"category":"intel","title":"가상 업무 판단","storage_mode":"excerpt","content":"Apply the synthetic rule in the fixture only.","relations":[{"kind":"derived_from","target_id":info,"target_version":1}]});
    let intel_submission = submit(&pool, &h, intel_doc, None).await;
    let intel = id(&accept(&pool, &a, &intel_submission).await["submission"]["item_id"]);
    assert_eq!(
        knowledge::read(
            &pool,
            &a,
            &json!({"op":"list","category":"info","tags":["업무:검증"],"query":"운영"})
        )
        .await
        .unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        knowledge::read(&pool, &a, &json!({"op":"list","query":"%"}))
            .await
            .unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let mut failed = source();
    failed["truth_state"] = json!("refuted");
    failed["outcome"] = json!("failed");
    failed["assessment"] = json!({"conditions":"Synthetic account in fixture","attempted_action":"Read unavailable route","observed":"Denied","reason":"Fixture permission absent","avoid":"Repeat without a grant","retry_when":"New authorized scope is proven"});
    let failed_submission = submit(&pool, &h, failed, Some((root, 1))).await;
    accept(&pool, &a, &failed_submission).await;
    let current = get(&pool, &a, root).await;
    let tags = current["item"]["document"]["tags"].as_array().unwrap();
    assert!(tags.contains(&json!("실패")));
    assert!(tags.contains(&json!("거짓")));
    let warnings = get(&pool, &a, intel).await;
    assert!(
        warnings["dependency_warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["item_id"] == json!(root) && v["current_version"] == 2)
    );
    let classified=knowledge::classify(&pool,&a,&json!({"item_id":root,"expected_version":2,"category":"info","tags":["업무:검증"],"reason":"Metadata curation only"})).await.unwrap();
    assert_eq!(classified["version"], 3);
    assert_eq!(
        get(&pool, &a, root).await["item"]["document"]["truth_state"],
        "refuted"
    );
    assert!(
        get(&pool, &a, root).await["item"]["document"]["tags"]
            .as_array()
            .unwrap()
            .contains(&json!("거짓"))
    );
    assert_eq!(
        knowledge::classify(
            &pool,
            &a,
            &json!({"item_id":root,"expected_version":2,"tags":[],"reason":"Stale write"})
        )
        .await
        .unwrap_err()
        .status
        .as_u16(),
        409
    );
    assert_eq!(knowledge::classify(&pool,&a,&json!({"item_id":root,"expected_version":3,"tags":[],"content":"forged","reason":"Forbidden body edit"})).await.unwrap_err().status.as_u16(),400);
    let mut repaired = source();
    repaired["truth_state"] = json!("supported");
    repaired["outcome"] = json!("success");
    let repair = submit(&pool, &later_h, repaired, Some((root, 3))).await;
    accept(&pool, &a, &repair).await;
    let current = get(&pool, &a, root).await;
    assert_eq!(current["item"]["version"], 4);
    assert_eq!(current["negative_history"].as_array().unwrap().len(), 2);
    let old = knowledge::read(&pool, &a, &json!({"op":"get","item_id":root,"version":2}))
        .await
        .unwrap();
    assert_eq!(old["item"]["document"]["outcome"], "failed");
    assert_eq!(old["item"]["document"]["assessment"]["observed"], "Denied");
    assert_eq!(
        knowledge::read(&pool, &a, &json!({"op":"list","negative_history":true}))
            .await
            .unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let page = knowledge::read(&pool, &a, &json!({"op":"history","item_id":root,"limit":2}))
        .await
        .unwrap();
    assert_eq!(page["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(page["next_before_version"], 3);
    let next = knowledge::read(
        &pool,
        &a,
        &json!({"op":"history","item_id":root,"before_version":3}),
    )
    .await
    .unwrap();
    assert_eq!(next["revisions"][0]["version"], 2);

    // Two accepted updates must never silently overwrite the same base version.
    let one = submit(&pool, &h, source(), Some((root, 4))).await;
    let two = submit(&pool, &later_h, source(), Some((root, 4))).await;
    let first_request = acceptance(&one);
    let second_request = acceptance(&two);
    let (first, second) = tokio::join!(
        knowledge::publish(&pool, &a, &first_request),
        knowledge::publish(&pool, &a, &second_request)
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let error = first.err().or(second.err()).unwrap();
    assert_eq!(error.code, "knowledge_version_conflict");
    assert_eq!(get(&pool, &a, root).await["item"]["version"], 5);
    let foreign_item_submission =
        submit(&pool, &actor(other, foreign, Role::Handler), source(), None).await;
    let foreign_item =
        id(&accept(&pool, &other_a, &foreign_item_submission).await["submission"]["item_id"]);
    let mut bad = source();
    bad["relations"] = json!([{"kind":"references","target_id":foreign_item,"target_version":1}]);
    let err=knowledge::submit(&pool,&h,&json!({"op":"submit","request_id":Uuid::new_v4(),"document":bad,"rationale":"Must reject a foreign edge"})).await.unwrap_err();
    assert_eq!(err.code, "relation_target_unavailable");
    assert_eq!(
        get(&pool, &a, root).await["item"]["document"]["sources"][0]["uri"],
        "https://example.com/manual"
    );
    let mut cyclic = source();
    cyclic["relations"] = json!([{"kind":"depends_on","target_id":info,"target_version":1}]);
    assert_eq!(knowledge::submit(&pool,&h,&json!({"op":"submit","request_id":Uuid::new_v4(),"target_id":root,"base_version":5,"document":cyclic,"rationale":"Cycle rejection"})).await.unwrap_err().code,"dependency_cycle");
    let rejected = submit(&pool, &h, source(), None).await;
    let rejection = json!({"submission_id":rejected["submission"]["id"],"decision":"reject","reason":"One-off evidence, not reusable"});
    let result = knowledge::publish(&pool, &a, &rejection).await.unwrap();
    assert_eq!(result["submission"]["status"], "rejected");
    assert!(result["submission"]["item_id"].is_null());
    assert_eq!(
        knowledge::publish(&pool, &a, &acceptance(&rejected))
            .await
            .unwrap_err()
            .code,
        "submission_already_decided"
    );
    assert_eq!(
        knowledge::publish(&pool, &a, &rejection).await.unwrap()["replayed"],
        true
    );

    for statement in [
        "UPDATE knowledge_revisions SET reason='changed' WHERE tenant_id=$1",
        "DELETE FROM knowledge_revisions WHERE tenant_id=$1",
        "DELETE FROM knowledge_items WHERE tenant_id=$1",
        "UPDATE knowledge_tags SET tag='changed' WHERE tenant_id=$1",
        "DELETE FROM knowledge_edges WHERE tenant_id=$1",
        "UPDATE knowledge_submissions SET rationale='changed' WHERE tenant_id=$1",
    ] {
        assert!(
            sqlx::query(statement)
                .bind(tenant)
                .execute(&pool)
                .await
                .is_err(),
            "History guard failed"
        );
    }
    assert!(
        sqlx::query("TRUNCATE knowledge_revisions,knowledge_tags,knowledge_edges")
            .execute(&pool)
            .await
            .is_err()
    );
    let history = knowledge::read(&pool, &a, &json!({"op":"history","item_id":root}))
        .await
        .unwrap();
    assert_eq!(history["revisions"].as_array().unwrap().len(), 5);
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_records WHERE tenant_id=$1 AND action='knowledge.decided'",
    )
    .bind(tenant)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit_count, 7);
    pool.close().await;
}

fn pack_headers(pack: &Value) -> Vec<&Value> {
    pack["knowledge"]
        .as_array()
        .unwrap()
        .iter()
        .chain(pack["cautions"].as_array().unwrap())
        .collect()
}
async fn context_request(pool: &PgPool, h: &Claims, key: Uuid, extra: Value) -> Value {
    let mut criteria =
        json!({"need":"근거와 과거 실패를 확인하여 가상 보고서를 작성","tags":["시스템:예시"]});
    for (key, value) in extra.as_object().unwrap() {
        criteria[key] = value.clone();
    }
    context::request(pool, h, &json!({"request_id":key,"criteria":criteria}))
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn context_overflow_preserves_all_cautions_and_returns_are_terminal() {
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let task = Uuid::new_v4();
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Owned large context fixture')")
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    for id in [task, other] {
        sqlx::query(
            "INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Preserve all context evidence')",
        )
        .bind(id)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
    }
    let h = actor(tenant, task, Role::Handler);
    let a = actor(tenant, task, Role::Analyst);
    for n in 0..20 {
        let mut document = source();
        document["category"] = json!("info");
        document["storage_mode"] = json!("excerpt");
        document["title"] = json!(format!("Owned caution {n}"));
        document["content"] = json!(format!("Owned fixture caution {n}: {}", "x".repeat(8000)));
        document["tags"] = json!(["scope:large-context"]);
        document["truth_state"] = json!("refuted");
        document["outcome"] = json!("failed");
        document["assessment"] = json!({"conditions":"Owned verification only","attempted_action":"Synthetic action","observed":"Owned synthetic failure","reason":"Fixture condition","avoid":"Repeat the synthetic failure","retry_when":"Fixture condition changes"});
        let submitted = submit(&pool, &h, document, None).await;
        let mut decision = acceptance(&submitted);
        decision["reuse"]["evidence"] = json!(
            &submitted["submission"]["document"]["content"]
                .as_str()
                .unwrap()[..100]
        );
        knowledge::publish(&pool, &a, &decision).await.unwrap();
    }
    let request = context_request(
        &pool,
        &h,
        Uuid::new_v4(),
        json!({"tags":["scope:large-context"],"max_references":1,"max_manifest_bytes":1024}),
    )
    .await;
    let delivered=context::curate(&pool,&a,&json!({"op":"deliver","request_id":request["request"]["id"],"selections":[],"gaps":["No positive record is required for this owned fixture"]})).await.unwrap();
    let pack = id(&delivered["pack"]["id"]);
    assert_eq!(delivered["pack"]["cautions"].as_array().unwrap().len(), 20);
    assert_eq!(delivered["pack"]["reference_count"], 20);
    let page = context::read(&pool, &h, &json!({"op":"pack","pack_id":pack}))
        .await
        .unwrap();
    assert_eq!(page["pack"]["page"]["caution_count"], 20);
    assert_eq!(page["pack"]["page"]["returned"], 1);
    assert_eq!(page["pack"]["page"]["next_offset"], 1);
    let foreign = actor(tenant, other, Role::Handler);
    assert_eq!(
        context::read(
            &pool,
            &foreign,
            &json!({"op":"pack","pack_id":pack,"offset":1})
        )
        .await
        .unwrap_err()
        .status
        .as_u16(),
        404
    );
    let input = json!({"request_id":Uuid::new_v4(),"target":"owned:context","objective":"Read the owned synthetic caution set","expected_output":"Acknowledge existing warnings only","references":[],"context_pack_id":pack});
    let order = work::delegate(&pool, &h, &input).await.unwrap();
    assert_eq!(
        work::delegate(&pool, &h, &input).await.unwrap()["replayed"],
        true
    );
    let contract: Value = sqlx::query_scalar("SELECT contract FROM work_orders WHERE id=$1")
        .bind(id(&order["work_order_id"]))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(contract["references"].as_array().unwrap().len(), 20);
    assert_eq!(contract["evidence"].as_array().unwrap().len(), 20);
    assert!(serde_json::to_vec(&contract).unwrap().len() > 131072);
    for evidence in contract["evidence"].as_array().unwrap() {
        assert_eq!(evidence["resolved"]["document"]["truth_state"], "refuted");
        assert_eq!(evidence["pack_id"], json!(pack));
    }
    let mut cross = input.clone();
    cross["request_id"] = json!(Uuid::new_v4());
    assert_eq!(
        work::delegate(&pool, &foreign, &cross)
            .await
            .unwrap_err()
            .status
            .as_u16(),
        404
    );
    let pending = context_request(
        &pool,
        &h,
        Uuid::new_v4(),
        json!({"tags":["scope:no-such-record"]}),
    )
    .await;
    let return_input = json!({"op":"return","request_id":pending["request"]["id"],"reason":"No existing source matches the requested selection"});
    assert_eq!(
        context::curate(&pool, &h, &return_input)
            .await
            .unwrap_err()
            .status
            .as_u16(),
        403
    );
    let returned = context::curate(&pool, &a, &return_input).await.unwrap();
    assert_eq!(returned["replayed"], false);
    assert_eq!(
        context::curate(&pool, &a, &return_input).await.unwrap()["replayed"],
        true
    );
    let state = context::read(
        &pool,
        &h,
        &json!({"op":"request","request_id":pending["request"]["id"]}),
    )
    .await
    .unwrap();
    assert_eq!(state["request"]["status"], "returned");
    assert_eq!(state["request"]["criteria"], pending["request"]["criteria"]);
    assert!(state["request"]["pack_id"].is_null());
    assert_eq!(context::curate(&pool,&a,&json!({"op":"deliver","request_id":pending["request"]["id"],"selections":[],"gaps":["Keep original return"]})).await.unwrap_err().code,"context_request_returned");
    assert!(
        sqlx::query("UPDATE context_requests SET status='pending',delivery=NULL WHERE id=$1")
            .bind(id(&pending["request"]["id"]))
            .execute(&pool)
            .await
            .is_err()
    );
    let impossible = context_request(
        &pool,
        &h,
        Uuid::new_v4(),
        json!({"tags":["scope:invalid-return"]}),
    )
    .await;
    assert!(
        sqlx::query("UPDATE context_requests SET status='returned',delivery='{}' WHERE id=$1")
            .bind(id(&impossible["request"]["id"]))
            .execute(&pool)
            .await
            .is_err()
    );
}
fn delivery(request: &Value, item: Uuid, version: i32) -> Value {
    json!({"op":"deliver","request_id":request["request"]["id"],"selections":[{"item_id":item,"version":version,"reason":"Registered report rule and its evidence"}],"gaps":[]})
}

#[tokio::test]
#[ignore = "requires the isolated compose.verify.yaml PostgreSQL database"]
async fn context_packs_pin_evidence_and_scope_reference_access() {
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    let db: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(db, "echelon_verification");
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    for t in [tenant, foreign] {
        sqlx::query("INSERT INTO tenants(id,name) VALUES($1,'Context fixture')")
            .bind(t)
            .execute(&pool)
            .await
            .unwrap();
    }
    let source_task = Uuid::new_v4();
    let handler_task = Uuid::new_v4();
    let analyst_task = Uuid::new_v4();
    let foreign_task = Uuid::new_v4();
    for (t, task) in [
        (tenant, source_task),
        (tenant, handler_task),
        (tenant, analyst_task),
        (foreign, foreign_task),
    ] {
        sqlx::query(
            "INSERT INTO tasks(id,tenant_id,goal) VALUES($1,$2,'Frozen synthetic Task goal')",
        )
        .bind(task)
        .bind(t)
        .execute(&pool)
        .await
        .unwrap();
    }
    let source_h = actor(tenant, source_task, Role::Handler);
    let h = actor(tenant, handler_task, Role::Handler);
    let a = actor(tenant, analyst_task, Role::Analyst);
    let foreign_a = actor(foreign, foreign_task, Role::Analyst);
    let base = submit(&pool, &source_h, source(), None).await;
    let root = id(&accept(&pool, &a, &base).await["submission"]["item_id"]);
    let rule_doc = json!({"category":"info","title":"가상 보고 규칙","storage_mode":"excerpt","content":"RULE_BODY_VERSION_ONE","tags":["시스템:예시"],"relations":[{"kind":"derived_from","target_id":root,"target_version":1}]});
    let rule_sub = submit(&pool, &source_h, rule_doc.clone(), None).await;
    let rule = id(&accept(&pool, &a, &rule_sub).await["submission"]["item_id"]);
    let mut failure = source();
    failure["truth_state"] = json!("refuted");
    failure["outcome"] = json!("failed");
    failure["assessment"] = json!({"conditions":"Fixture account","attempted_action":"Generate a fixture report","observed":"SYNTHETIC_FAILURE_DETAIL","reason":"Fixture grant absent","avoid":"Repeat with the same grant","retry_when":"The grant is independently proven"});
    let failed = submit(&pool, &source_h, failure.clone(), Some((root, 1))).await;
    accept(&pool, &a, &failed).await;
    let corrected = submit(&pool, &source_h, source(), Some((root, 2))).await;
    accept(&pool, &a, &corrected).await;
    failure["title"] = json!("Separate matching failure");
    let additional = submit(&pool, &source_h, failure.clone(), None).await;
    let separate = id(&accept(&pool, &a, &additional).await["submission"]["item_id"]);
    failure["tags"] = json!(["scope:unrelated"]);
    let unrelated = submit(&pool, &source_h, failure, None).await;
    let unrelated_id = id(&accept(&pool, &a, &unrelated).await["submission"]["item_id"]);
    let opposition = json!({"category":"intel","title":"Registered counter-evidence","storage_mode":"excerpt","content":"COUNTER_EVIDENCE_BODY","tags":["scope:counter"],"relations":[{"kind":"contradicts","target_id":rule,"target_version":1}]});
    let counter = submit(&pool, &source_h, opposition, None).await;
    let counter_id = id(&accept(&pool, &a, &counter).await["submission"]["item_id"]);

    let key = Uuid::new_v4();
    let request = context_request(&pool, &h, key, json!({})).await;
    assert_eq!(request["request"]["status"], "pending");
    assert_eq!(
        context_request(&pool, &h, key, json!({})).await["replayed"],
        true
    );
    assert_eq!(
        context::request(
            &pool,
            &h,
            &json!({"request_id":key,"criteria":{"need":"Changed intent","tags":["시스템:예시"]}})
        )
        .await
        .unwrap_err()
        .code,
        "context_request_conflict"
    );
    let request_id = request["request"]["id"].clone();
    assert_eq!(
        context::read(
            &pool,
            &source_h,
            &json!({"op":"request","request_id":request_id})
        )
        .await
        .unwrap_err()
        .status
        .as_u16(),
        404
    );
    assert_eq!(
        context::curate(
            &pool,
            &foreign_a,
            &json!({"op":"request","request_id":request_id})
        )
        .await
        .unwrap_err()
        .status
        .as_u16(),
        404
    );
    let candidates = context::curate(
        &pool,
        &a,
        &json!({"op":"candidates","request_id":request_id}),
    )
    .await
    .unwrap();
    assert!(
        candidates["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["item_id"] == json!(root) && c["version"] == 2)
    );
    assert!(
        !serde_json::to_string(&candidates)
            .unwrap()
            .contains("RULE_BODY_VERSION_ONE")
    );
    let query = delivery(&request, rule, 1);
    let keyword_request = context_request(&pool, &h, Uuid::new_v4(), json!({"query":"보고"})).await;
    let keyword_candidates = context::curate(
        &pool,
        &a,
        &json!({"op":"candidates","request_id":keyword_request["request"]["id"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        keyword_candidates["candidates"].as_array().unwrap().len(),
        1
    );
    assert_eq!(keyword_candidates["candidates"][0]["item_id"], json!(rule));
    let literal_request = context_request(&pool, &h, Uuid::new_v4(), json!({"query":"%"})).await;
    assert!(
        context::curate(
            &pool,
            &a,
            &json!({"op":"candidates","request_id":literal_request["request"]["id"]})
        )
        .await
        .unwrap()["candidates"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        context::curate(&pool, &h, &query)
            .await
            .unwrap_err()
            .status
            .as_u16(),
        403
    );
    let delivered = context::curate(&pool, &a, &query).await.unwrap();
    let pack = &delivered["pack"];
    let pack_id = id(&pack["id"]);
    assert_eq!(
        context::curate(&pool, &a, &json!({"op":"pack","pack_id":pack_id}))
            .await
            .unwrap()["pack"],
        *pack
    );
    assert_eq!(
        context::curate(&pool, &foreign_a, &json!({"op":"pack","pack_id":pack_id}))
            .await
            .unwrap_err()
            .status
            .as_u16(),
        404
    );
    assert_eq!(pack["goal"], "Frozen synthetic Task goal");
    assert_eq!(pack["reference_count"], 6);
    let headers = pack_headers(pack);
    assert!(!headers.iter().any(|r| r["item_id"] == json!(unrelated_id)));
    assert!(
        pack["cautions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["item_id"] == json!(root) && r["version"] == 2)
    );
    assert!(
        pack["cautions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["item_id"] == json!(separate))
    );
    assert!(pack["cautions"].as_array().unwrap().iter().any(|r| {
        r["item_id"] == json!(counter_id)
            && r["reason_codes"]
                .as_array()
                .unwrap()
                .contains(&json!("contradiction_related"))
    }));
    let manifest_text = serde_json::to_string(pack).unwrap();
    assert!(!manifest_text.contains("RULE_BODY_VERSION_ONE"));
    assert!(!manifest_text.contains("SYNTHETIC_FAILURE_DETAIL"));
    assert_eq!(
        context::curate(&pool, &a, &query).await.unwrap()["pack"],
        *pack
    );
    assert_eq!(
        context::read(&pool, &h, &json!({"op":"pack","pack_id":pack_id}))
            .await
            .unwrap()["pack"],
        *pack
    );
    let rule_ref = id(&headers
        .iter()
        .find(|r| r["item_id"] == json!(rule))
        .unwrap()["ref_id"]);
    let resolved = context::read(
        &pool,
        &h,
        &json!({"op":"resolve","pack_id":pack_id,"ref_id":rule_ref}),
    )
    .await
    .unwrap();
    assert_eq!(resolved["document"]["content"], "RULE_BODY_VERSION_ONE");
    assert_eq!(resolved["links"].as_array().unwrap().len(), 1);
    let root_ref = resolved["links"][0]["ref_id"].clone();
    assert_eq!(
        context::read(
            &pool,
            &h,
            &json!({"op":"resolve","pack_id":pack_id,"ref_id":root_ref})
        )
        .await
        .unwrap()["reference"]["version"],
        1
    );
    let failed_ref = id(&headers
        .iter()
        .find(|r| r["item_id"] == json!(root) && r["version"] == 2)
        .unwrap()["ref_id"]);
    assert_eq!(
        context::read(
            &pool,
            &h,
            &json!({"op":"resolve","pack_id":pack_id,"ref_id":failed_ref})
        )
        .await
        .unwrap()["document"]["assessment"]["observed"],
        "SYNTHETIC_FAILURE_DETAIL"
    );
    for stranger in [&source_h, &actor(foreign, foreign_task, Role::Handler)] {
        assert_eq!(
            context::read(&pool, stranger, &json!({"op":"pack","pack_id":pack_id}))
                .await
                .unwrap_err()
                .status
                .as_u16(),
            404
        );
        assert_eq!(
            context::read(
                &pool,
                stranger,
                &json!({"op":"resolve","pack_id":pack_id,"ref_id":rule_ref})
            )
            .await
            .unwrap_err()
            .status
            .as_u16(),
            404
        );
    }
    assert_eq!(
        context::read(
            &pool,
            &h,
            &json!({"op":"resolve","pack_id":pack_id,"ref_id":Uuid::new_v4()})
        )
        .await
        .unwrap_err()
        .status
        .as_u16(),
        404
    );
    let mut new_rule = rule_doc;
    new_rule["content"] = json!("RULE_BODY_VERSION_TWO");
    let new_sub = submit(&pool, &source_h, new_rule, Some((rule, 1))).await;
    accept(&pool, &a, &new_sub).await;
    let old = context::read(
        &pool,
        &h,
        &json!({"op":"resolve","pack_id":pack_id,"ref_id":rule_ref}),
    )
    .await
    .unwrap();
    assert_eq!(old["document"]["content"], "RULE_BODY_VERSION_ONE");
    assert_eq!(old["live_notice"]["current_version"], 2);
    assert_eq!(old["live_notice"]["version_changed"], true);
    assert_eq!(
        context::read(&pool, &h, &json!({"op":"pack","pack_id":pack_id}))
            .await
            .unwrap()["pack"],
        *pack
    );
    let concurrent = context_request(&pool, &h, Uuid::new_v4(), json!({})).await;
    let payload = delivery(&concurrent, rule, 1);
    let (first, second) = tokio::join!(
        context::curate(&pool, &a, &payload),
        context::curate(&pool, &a, &payload)
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first["pack"], second["pack"]);
    assert_ne!(first["replayed"], second["replayed"]);
    assert_eq!(
        context::read(
            &pool,
            &h,
            &json!({"op":"resolve","pack_id":first["pack"]["id"],"ref_id":rule_ref})
        )
        .await
        .unwrap_err()
        .status
        .as_u16(),
        404
    );
    for extra in [
        json!({"max_references":1}),
        json!({"max_manifest_bytes":1024}),
    ] {
        let small = context_request(&pool, &h, Uuid::new_v4(), extra).await;
        let delivered = context::curate(&pool, &a, &delivery(&small, rule, 1))
            .await
            .unwrap();
        assert_eq!(delivered["pack"]["reference_count"], 7);
        let mut offset = 0;
        let mut seen = std::collections::BTreeSet::new();
        loop {
            let page = context::read(
                &pool,
                &h,
                &json!({"op":"pack","pack_id":delivered["pack"]["id"],"offset":offset,"limit":1}),
            )
            .await
            .unwrap();
            assert_eq!(page["pack"]["reference_count"], 7);
            for entry in page["pack"]["knowledge"]
                .as_array()
                .unwrap()
                .iter()
                .chain(page["pack"]["cautions"].as_array().unwrap())
            {
                assert!(seen.insert(entry["ref_id"].as_str().unwrap().to_owned()));
            }
            let Some(next) = page["pack"]["page"]["next_offset"].as_u64() else {
                break;
            };
            offset = next;
        }
        assert_eq!(seen.len(), 7);
        let state = context::read(
            &pool,
            &h,
            &json!({"op":"request","request_id":small["request"]["id"]}),
        )
        .await
        .unwrap();
        assert_eq!(state["request"]["status"], "delivered");
    }
    let empty = context_request(
        &pool,
        &h,
        Uuid::new_v4(),
        json!({"tags":["scope:no-match"]}),
    )
    .await;
    let empty_pack=context::curate(&pool,&a,&json!({"op":"deliver","request_id":empty["request"]["id"],"selections":[],"gaps":["No registered source matches the requested scope"]})).await.unwrap();
    assert_eq!(empty_pack["pack"]["reference_count"], 0);
    for sql in [
        "UPDATE context_packs SET manifest='{}' WHERE tenant_id=$1",
        "DELETE FROM context_pack_refs WHERE tenant_id=$1",
        "DELETE FROM context_requests WHERE tenant_id=$1",
        "UPDATE context_requests SET criteria='{}' WHERE tenant_id=$1",
    ] {
        assert!(sqlx::query(sql).bind(tenant).execute(&pool).await.is_err());
    }
    assert!(
        sqlx::query("TRUNCATE context_requests,context_packs,context_pack_refs")
            .execute(&pool)
            .await
            .is_err()
    );
    let leaks:i64=sqlx::query_scalar("SELECT count(*) FROM audit_records WHERE tenant_id=$1 AND (details::text LIKE '%RULE_BODY%' OR details::text LIKE '%SYNTHETIC_FAILURE_DETAIL%')").bind(tenant).fetch_one(&pool).await.unwrap();
    assert_eq!(leaks, 0);
    pool.close().await;
}
