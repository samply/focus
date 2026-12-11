mod ast;
mod banner;
mod beam;
mod blaze;
mod config;
mod cql;
mod db;
mod errors;
mod eucaim_api;
mod eucaim_beacon;
mod eucaim_sql;
mod exporter;
mod flavours;
mod graceful_shutdown;
mod intermediate_rep;
mod lensql;
mod logger;
mod metrics;
mod mr;
mod organization;
mod task_processing;
mod transformed;
mod util;
use sqlx::Row;

use base64::engine::general_purpose;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use beam_lib::{TaskRequest, TaskResult};
use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use laplace_rs::ObfCache;
use organization::OrganizationCache;
use tokio::sync::Mutex;

use crate::blaze::parse_blaze_query_payload_ast;
use crate::config::EndpointType;
use crate::util::{base64_decode, is_cql_tampered_with, obfuscate_counts_mr};
use crate::{config::CONFIG, errors::FocusError};
use blaze::{CqlQuery, Language};

use std::collections::{HashMap, HashSet};
use std::ops::DerefMut;
use std::process::ExitCode;
use std::str;
use std::sync::Arc;
use std::time::Instant;
use std::{process::exit, time::Duration};

use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, trace, warn};

// result cache
type SearchQuery = String;
type Obfuscated = bool;
type QueryResult = String;
type CachedCounts = Option<metrics::ResultCounts>;
type BeamTask = TaskRequest<String>;
type BeamResult = TaskResult<beam_lib::RawString>;

#[derive(Clone, PartialEq, Debug, Copy, Serialize, Deserialize, Eq, Hash, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum Transform {
    Lens,
    #[default]
    None,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct Metadata {
    project: String,
    task_type: Option<exporter::TaskType>,
    #[serde(default)]
    transform: Transform,
    lensql_version: Option<u8>,
}

#[derive(Debug, Clone, Default)]
struct QueryResultCache {
    queries_to_cache: HashSet<String>,
    cache: HashMap<(SearchQuery, Obfuscated, Transform), (QueryResult, CachedCounts, Instant)>,
}

impl QueryResultCache {
    const TTL: Duration = Duration::from_secs(24 * 60 * 60); //24h

    pub fn new() -> Self {
        if let Some(filename) = &CONFIG.queries_to_cache {
            match std::fs::read_to_string(filename) {
                Ok(content) => {
                    let queries_to_cache = content
                        .lines()
                        .map(ToOwned::to_owned)
                        .collect::<HashSet<String>>();
                    return Self {
                        cache: Default::default(),
                        queries_to_cache,
                    };
                }
                Err(e) => {
                    warn!(
                        "Cannot read queries to cache from file {}: {e}",
                        filename.display()
                    );
                }
            };
        }

        Self {
            cache: Default::default(),
            queries_to_cache: Default::default(),
        }
    }

    pub fn insert(
        &mut self,
        key: (SearchQuery, Obfuscated, Transform),
        value: QueryResult,
        counts: CachedCounts,
    ) {
        let created = Instant::now();
        self.cache.insert(key, (value, counts, created));
    }

    pub fn get(&self, key: &(SearchQuery, Obfuscated, Transform)) -> QueryResultCacheOutcome<'_> {
        if !self.queries_to_cache.contains(&key.0) {
            return QueryResultCacheOutcome::DontCache;
        }
        if let Some((result, counts, created)) = self.cache.get(key) {
            if Instant::now().duration_since(*created) < Self::TTL {
                return QueryResultCacheOutcome::Cached(result, counts);
            }
        }
        QueryResultCacheOutcome::ShouldCache
    }
}

#[must_use]
pub enum QueryResultCacheOutcome<'a> {
    Cached(&'a QueryResult, &'a CachedCounts),
    ShouldCache,
    DontCache,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
struct EucaimResponse {
    collections: Vec<Collection>,
    #[serde(default)]
    total: TotalCount, // not used by FE, should be removed from the API
    #[serde(default)]
    provider: String,
    #[serde(default)]
    provider_icon: String,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(rename_all(deserialize = "camelCase"))]
struct Collection {
    age_range: AgeRange,
    body_parts: Vec<String>,
    description: String,
    gender: Vec<String>,
    id: String,
    modalities: Vec<String>,
    name: String,
    studies_count: i32,
    subjects_count: i32,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
struct AgeRange {
    #[serde(default)]
    min: f32,
    #[serde(default)]
    max: f32,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
struct TotalCount {
    studies_count: i32,
    subjects_count: i32,
}

#[tokio::main]
pub async fn main() -> ExitCode {
    if let Err(e) = logger::init_logger() {
        error!("Cannot initalize logger: {}", e);
        exit(1);
    };
    banner::print_banner();

    trace!("WARNING: You are running Focus in trace logging. This log level outputs unobfuscated result counts and is only intended for debugging the obfuscation. To avoid privacy risks, please check if that log level is appropriate. Consider using \"info\" or \"warn\".");

    let _ = CONFIG.api_key; // Initialize config

    tokio::select! {
        _ = graceful_shutdown::wait_for_signal() => {
            ExitCode::SUCCESS
        },
        code = main_loop() => {
            code
        }
    }
}

type DbPool = sqlx::PgPool;

async fn get_db_pool() -> Result<Option<DbPool>, ExitCode> {
    use tracing::info;

    if let Some(connection_string) = CONFIG.postgres_connection_string.clone() {
        match db::get_pg_connection_pool(&connection_string, CONFIG.max_db_attempts).await {
            Err(e) => {
                error!("Error connecting to database: {}", e);
                Err(ExitCode::from(8))
            }

            Ok(pool) => {
                info!("Postgresql connection established");
                Ok(Some(pool))
            }
        }
    } else {
        Ok(None)
    }
}

async fn main_loop() -> ExitCode {
    let db_pool = match get_db_pool().await {
        Ok(pool) => pool,
        Err(code) => {
            return code;
        }
    };
    let endpoint_service_available: fn() -> BoxFuture<'static, bool> = match CONFIG.endpoint_type {
        EndpointType::Blaze => || blaze::check_availability().boxed(),
        EndpointType::Omop
        | EndpointType::EucaimApi
        | EndpointType::EucaimBeacon
        | EndpointType::LensqlPassthrough => || async { true }.boxed(), // TODO health check
        EndpointType::EucaimSql => || async { true }.boxed(),
        EndpointType::BlazeAndSql => || blaze::check_availability().boxed(),
        EndpointType::Sql => || async { true }.boxed(),
    };
    let mut failures = 0;
    while !(beam::check_availability().await && endpoint_service_available().await) {
        failures += 1;
        if failures >= CONFIG.retry_count {
            error!(
                "Encountered too many errors -- exiting after {} attempts.",
                CONFIG.retry_count
            );
            return ExitCode::from(22);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        warn!(
            "Retrying connection (attempt {}/{})",
            failures, CONFIG.retry_count
        );
    }
    let query_result_cache = Arc::new(Mutex::new(QueryResultCache::new()));
    let obf_cache = Arc::new(Mutex::new(ObfCache {
        cache: Default::default(),
    }));
    let organization_cache = Arc::new(Mutex::new(OrganizationCache {
        cache: Default::default(),
    }));
    task_processing::process_tasks(move |task| {
        let obf_cache = obf_cache.clone();
        let organization_cache = organization_cache.clone();
        let query_result_cache = query_result_cache.clone();
        process_task(
            task,
            obf_cache,
            organization_cache,
            query_result_cache,
            db_pool.clone(),
        )
        .boxed_local()
    })
    .await;
    ExitCode::FAILURE
}

async fn process_task(
    task: &BeamTask,
    obf_cache: Arc<Mutex<ObfCache>>,
    organization_cache: Arc<Mutex<OrganizationCache>>,
    query_result_cache: Arc<Mutex<QueryResultCache>>,
    db_pool: Option<DbPool>,
) -> Result<BeamResult, FocusError> {
    debug!("Processing task {}", task.id);

    trace!("{}", &task.body);

    let metadata: Metadata = serde_json::from_value(task.metadata.clone()).unwrap_or(Metadata {
        project: "default_obfuscation".to_string(),
        task_type: None,
        transform: Transform::None,
        lensql_version: None,
    });

    debug!("{:?}", &metadata);

    if metadata.project == "focus-healthcheck" {
        return Ok(beam::beam_result::succeeded(
            CONFIG.beam_app_id_long.clone(),
            vec![task.from.clone()],
            task.id,
            "healthy".into(),
        ));
    }
    if metadata.project == "exporter" {
        let Some(task_type) = metadata.task_type else {
            return Err(FocusError::MissingExporterTaskType);
        };
        let mut body = task.body.clone();
        return run_exporter_query(task, &mut body, task_type).await;
    }
    if let Some(version) = metadata.lensql_version {
        return Ok(lensql::run(task, &metadata.project, version, obf_cache).await);
    }

    match CONFIG.endpoint_type {
        EndpointType::Blaze => {
            let mut generated_from_ast: bool = false;
            let mut criteria: Vec<metrics::Criterion> = Vec::new();
            let mut flavour_name: String = metadata.project.clone();
            let data = base64_decode(&task.body)?;
            let query: CqlQuery = match serde_json::from_slice::<Language>(&data)? {
                Language::Cql(cql_query) => {
                    if CONFIG
                        .cql_projects_enabled
                        .as_ref()
                        .is_some_and(|projects| projects.contains(&metadata.project))
                    {
                        cql_query
                    } else {
                        return Err(FocusError::CqlLangNotEnabled);
                    }
                }
                Language::Ast(ast_query) => {
                    generated_from_ast = true;
                    let cql_flavour = if let Some(cql_flavour) = CONFIG.cql_flavour {
                        //same FEs query blazes with different FHIR profiles
                        cql_flavour
                    } else {
                        metadata.project.parse()?
                    };
                    flavour_name = cql_flavour.name().to_string();
                    let ast = parse_blaze_query_payload_ast(&ast_query.payload)?;
                    criteria = metrics::extract_criteria(&ast);
                    serde_json::from_str(&cql::generate_body(ast, cql_flavour)?)?
                }
            };
            run_cql_query(
                task,
                &query,
                obf_cache,
                organization_cache,
                query_result_cache,
                metadata.project,
                metadata.transform,
                generated_from_ast,
                &flavour_name,
                criteria,
            )
            .await
        }
        EndpointType::BlazeAndSql => {
            let mut generated_from_ast: bool = false;
            let mut criteria: Vec<metrics::Criterion> = Vec::new();
            let mut flavour_name: String = metadata.project.clone();
            let data = base64_decode(&task.body)?;
            let query_maybe: Result<Language, serde_json::Error> = serde_json::from_slice(&data);
            if let Ok(cql_query) = query_maybe {
                let query = match cql_query {
                    Language::Cql(cql_query) => {
                        if CONFIG
                            .cql_projects_enabled
                            .as_ref()
                            .is_some_and(|projects| projects.contains(&metadata.project))
                        {
                            cql_query
                        } else {
                            return Err(FocusError::CqlLangNotEnabled);
                        }
                    }
                    Language::Ast(ast_query) => {
                        generated_from_ast = true;
                        let project_flavour: crate::flavours::Flavour = metadata.project.parse()?;
                        flavour_name = project_flavour.name().to_string();
                        let ast = parse_blaze_query_payload_ast(&ast_query.payload)?;
                        criteria = metrics::extract_criteria(&ast);
                        serde_json::from_str(&cql::generate_body(ast, project_flavour)?)?
                    }
                };
                run_cql_query(
                    task,
                    &query,
                    obf_cache,
                    organization_cache,
                    query_result_cache,
                    metadata.project, //so far no deviation from project name for this type of endpoint
                    metadata.transform,
                    generated_from_ast,
                    &flavour_name,
                    criteria,
                )
                .await
            } else {
                let sql_query: db::SqlQuery = serde_json::from_slice(&data)?;
                if let Some(pool) = db_pool {
                    run_sql_key_query(task, pool, sql_query, query_result_cache).await
                } else {
                    Err(FocusError::CannotConnectToDatabase(
                        "SQL task but no connection String in config".into(),
                    ))
                }
            }
        }
        EndpointType::Sql => {
            let data = base64_decode(&task.body)?;
            let query_maybe: Result<db::SqlQuery, serde_json::Error> =
                serde_json::from_slice(&(data));
            if let Ok(sql_query) = query_maybe {
                if let Some(pool) = db_pool {
                    run_sql_key_query(task, pool, sql_query, query_result_cache).await
                } else {
                    Err(FocusError::CannotConnectToDatabase(
                        "SQL task but no connection String in config".into(),
                    ))
                }
            } else {
                warn!(
                    "Wrong type of query for an SQL only store: {}, {:?}",
                    CONFIG.endpoint_type, data
                );
                Ok(beam::beam_result::perm_failed(
                    CONFIG.beam_app_id_long.clone(),
                    vec![task.from.clone()],
                    task.id,
                    format!(
                        "Wrong type of query for an SQL only store: {}, {:?}",
                        CONFIG.endpoint_type, data
                    ),
                ))
            }
        }
        EndpointType::LensqlPassthrough => Err(FocusError::QueryNotAllowed(
            "this site answers LensQL queries only".into(),
        )),
        EndpointType::Omop => {
            let decoded = util::base64_decode(&task.body)?;
            let intermediate_rep_query: intermediate_rep::IntermediateRepQuery =
                serde_json::from_slice(&decoded)?;
            //TODO check that the language is ast
            let query_decoded = general_purpose::STANDARD
                .decode(intermediate_rep_query.query)
                .map_err(FocusError::DecodeError)?;
            let ast: ast::Ast = serde_json::from_slice(&query_decoded)?;

            Ok(run_intermediate_rep_query(task, ast).await?)
        }
        EndpointType::EucaimBeacon => {
            let decoded = util::base64_decode(&task.body)?;
            let intermediate_rep_query: intermediate_rep::IntermediateRepQuery =
                serde_json::from_slice(&decoded)?;
            //TODO check that the language is ast
            let query_decoded = general_purpose::STANDARD
                .decode(intermediate_rep_query.query)
                .map_err(FocusError::DecodeError)?;
            let ast: ast::Ast = serde_json::from_slice(&query_decoded)?;

            Ok(run_eucaim_beacon_query(task, ast).await?)
        }
        EndpointType::EucaimApi => {
            let decoded = util::base64_decode(&task.body)?;
            let intermediate_rep_query: intermediate_rep::IntermediateRepQuery =
                serde_json::from_slice(&decoded)?;
            //TODO check that the language is ast
            let query_decoded = general_purpose::STANDARD
                .decode(intermediate_rep_query.query)
                .map_err(FocusError::DecodeError)?;
            let ast: ast::Ast = serde_json::from_slice(&query_decoded)?;

            Ok(run_eucaim_api_query(task, ast).await?)
        }
        EndpointType::EucaimSql => {
            let decoded = util::base64_decode(&task.body)?;
            let intermediate_rep_query: intermediate_rep::IntermediateRepQuery =
                serde_json::from_slice(&decoded)?;
            //TODO check that the language is ast
            let query_decoded = general_purpose::STANDARD
                .decode(intermediate_rep_query.query)
                .map_err(FocusError::DecodeError)?;
            let ast: ast::Ast = serde_json::from_slice(&query_decoded)?;

            let sql_query_maybe = eucaim_sql::build_eucaim_sql_query(ast);
            if let Ok(sql_query) = sql_query_maybe {
                if let Some(pool) = db_pool {
                    run_eucaim_sql_query(task, pool, sql_query, query_result_cache).await
                } else {
                    Err(FocusError::CannotConnectToDatabase(
                        "SQL task but no connection String in config".into(),
                    ))
                }
            } else {
                warn!(
                    "Wrong type of query for an SQL only store: {}, {:?}",
                    CONFIG.endpoint_type, decoded
                );
                Ok(beam::beam_result::perm_failed(
                    CONFIG.beam_app_id_long.clone(),
                    vec![task.from.clone()],
                    task.id,
                    format!(
                        "Wrong type of query for an SQL only store: {}, {:?}",
                        CONFIG.endpoint_type, decoded
                    ),
                ))
            }
        }
    }
}

async fn run_eucaim_sql_query(
    task: &TaskRequest<String>,
    pool: sqlx::Pool<sqlx::Postgres>,
    sql_query: String,
    query_result_cache: Arc<Mutex<QueryResultCache>>,
) -> Result<TaskResult<beam_lib::RawString>, FocusError> {
    let should_cache =
        match query_result_cache
            .lock()
            .await
            .get(&(sql_query.clone(), false, Transform::None))
        {
            QueryResultCacheOutcome::Cached(result, _) => {
                return Ok(beam::beam_result::succeeded(
                    CONFIG.beam_app_id_long.clone(),
                    vec![task.from.clone()],
                    task.id,
                    BASE64.encode(result),
                ));
            }
            QueryResultCacheOutcome::ShouldCache => true,
            QueryResultCacheOutcome::DontCache => false,
        };
    let result = db::process_sql_task(&pool, &(sql_query)).await;
    let provider_icon = CONFIG
        .provider_icon
        .as_deref()
        .unwrap_or(include_str!("../resources/default_provider_icon"));

    let mut response: EucaimResponse = EucaimResponse {
        collections: Vec::new(),
        total: TotalCount {
            studies_count: 0,
            subjects_count: 0,
        },
        provider: CONFIG.provider.clone().unwrap_or_default(),
        provider_icon: provider_icon.to_owned(),
    };
    let mut studies_count: i32 = 0;
    let mut subjects_count: i32 = 0;
    if let Ok(rows) = result {
        trace!("{:?}", &rows);
        for row in rows {
            let collection: Collection = Collection {
                age_range: AgeRange { min: 0., max: 0. },
                body_parts: Vec::new(),
                description: row.get("description"),
                gender: Vec::new(),
                id: row.get("id"),
                modalities: Vec::new(),
                name: row.get("name"),
                studies_count: row.get("studies_count"),
                subjects_count: row.get("subjects_count"),
            };
            studies_count += collection.studies_count;
            subjects_count += collection.subjects_count;
            response.collections.push(collection);
        }
        response.total.studies_count = studies_count;
        response.total.subjects_count = subjects_count;

        let response_json: String = serde_json::to_string(&response)
            .map_err(|e| FocusError::SerializationError(e.to_string()))?;

        if should_cache {
            query_result_cache.lock().await.insert(
                (sql_query, false, Transform::None),
                response_json.clone(),
                None,
            );
        }

        Ok(beam::beam_result::succeeded(
            CONFIG.beam_app_id_long.clone(),
            vec![task.clone().from],
            task.id,
            BASE64.encode(&response_json),
        ))
    } else {
        error!("Eucaim SQL query failed: {}", result.unwrap_err());
        Err(FocusError::QueryResultBad(
            "Query executed but result not readable".into(),
        ))
    }
}

async fn run_sql_key_query(
    task: &TaskRequest<String>,
    pool: sqlx::Pool<sqlx::Postgres>,
    sql_query: db::SqlQuery,
    query_result_cache: Arc<Mutex<QueryResultCache>>,
) -> Result<TaskResult<beam_lib::RawString>, FocusError> {
    let should_cache = match query_result_cache.lock().await.get(&(
        sql_query.payload.clone(),
        false,
        Transform::None,
    )) {
        QueryResultCacheOutcome::Cached(result, _) => {
            return Ok(beam::beam_result::succeeded(
                CONFIG.beam_app_id_long.clone(),
                vec![task.from.clone()],
                task.id,
                BASE64.encode(result),
            ));
        }
        QueryResultCacheOutcome::ShouldCache => true,
        QueryResultCacheOutcome::DontCache => false,
    };
    let result = db::process_sql_key_task(&pool, &(sql_query.payload)).await;
    if let Ok(rows) = result {
        let rows_json = db::serialize_rows(rows)?;

        if should_cache {
            query_result_cache.lock().await.insert(
                (sql_query.payload, false, Transform::None),
                rows_json.to_string(),
                None,
            );
        }

        Ok(beam::beam_result::succeeded(
            CONFIG.beam_app_id_long.clone(),
            vec![task.clone().from],
            task.id,
            BASE64.encode(serde_json::to_string(&rows_json)?),
        ))
    } else {
        error!("SQL key query failed: {}", result.unwrap_err());
        Err(FocusError::QueryResultBad(
            "Query executed but result not readable".into(),
        ))
    }
}

async fn run_cql_query(
    task: &BeamTask,
    query: &CqlQuery,
    obf_cache: Arc<Mutex<ObfCache>>,
    organization_cache: Arc<Mutex<OrganizationCache>>,
    query_result_cache: Arc<Mutex<QueryResultCache>>,
    cql_flavour: String,
    transform: Transform,
    generated_from_ast: bool,
    flavour: &str,
    criteria: Vec<metrics::Criterion>,
) -> Result<BeamResult, FocusError> {
    let encoded_query =
        query.lib["content"][0]["data"]
            .as_str()
            .ok_or(FocusError::ParsingError(format!(
                "Not a valid library: Field .content[0].data not found. Library: {}",
                query.lib
            )))?;

    let obfuscate =
        CONFIG.obfuscate == config::Obfuscate::Yes && !CONFIG.unobfuscated.contains(&cql_flavour);

    let started = Instant::now();

    let should_cache = match query_result_cache.lock().await.get(&(
        encoded_query.to_string(),
        obfuscate,
        transform,
    )) {
        QueryResultCacheOutcome::Cached(result, counts) => {
            record_search_event(metrics::SearchEvent {
                task_id: task.id.to_string(),
                from: task.from.to_string(),
                project: cql_flavour.clone(),
                flavour: flavour.to_string(),
                processing_ms: started.elapsed().as_millis() as u64,
                cached: true,
                status: "succeeded".into(),
                outcome: metrics::Outcome::Success.as_str().into(),
                criteria: criteria.clone(),
                result: counts.clone(),
                ..Default::default()
            });
            return Ok(beam::beam_result::succeeded(
                CONFIG.beam_app_id_long.clone(),
                vec![task.from.clone()],
                task.id,
                BASE64.encode(result),
            ));
        }
        QueryResultCacheOutcome::ShouldCache => true,
        QueryResultCacheOutcome::DontCache => false,
    };

    let query = if generated_from_ast {
        query.clone()
    } else {
        replace_cql_library(query.clone())?
    };

    trace!("Library: {}", &query.lib);
    trace!("Measure: {}", &query.measure);

    let cql_result = blaze::run_cql_query(&query.lib, &query.measure).await?;

    trace!("MeasureReport with unobfuscated values: {}", &cql_result);

    let true_counts = metrics::extract_result_counts(&serde_json::from_str(&cql_result)?);

    let cql_result_new: String = match obfuscate {
        true => obfuscate_counts_mr(
            &cql_result,
            obf_cache.lock().await.deref_mut(),
            CONFIG.obfuscate_zero,
            CONFIG.obfuscate_below_10_mode,
            CONFIG.delta_patient,
            CONFIG.delta_specimen,
            CONFIG.delta_diagnosis,
            CONFIG.delta_procedures,
            CONFIG.delta_medication_statements,
            CONFIG.delta_histo,
            CONFIG.epsilon,
            CONFIG.rounding_step,
            CONFIG.obfuscate_bbmri_eric_way,
        )?,
        false => cql_result,
    };

    // Organization FHIR IDs need to be replaced with Organization directory IDs before transformation because transformation does not have to be turned on for every project using blaze
    // FHIR organization IDs are only replaced in BBMRI project (bbmri and miabis CQL flavours)

    let mr_result_org = match cql_flavour.as_str() {
        "bbmri" | "miabis" => {
            // Organization FHIR IDs need to be replaced with Organization directory IDs before transformation because transformation does not have to be turned on for every project using blaze
            let result_mr: mr::MeasureReport = serde_json::from_str(&cql_result_new)?;

            let mr_result_org = organization::replace_org_fhir_ids_with_org_directory_ids(
                result_mr,
                organization_cache.lock().await.deref_mut(),
            )
            .await?;

            let mr_org_string = serde_json::to_string(&mr_result_org).unwrap_or(
                "Measure report in a wrong format after Organization ID replacement".to_string(),
            );

            trace!(
                "MeasureReport with org FHIR IDs replaced with org Directory IDs: {}",
                mr_org_string
            );

            mr_org_string.to_string()
        }
        _ => cql_result_new,
    };

    let result_string = match transform {
        Transform::Lens => {
            let result_mr: mr::MeasureReport = serde_json::from_str(&mr_result_org)?;
            let result_json = mr::transform_lens(result_mr)?;
            serde_json::to_string(&result_json)
                .map_err(|e| FocusError::SerializationError(e.to_string()))?
        }
        Transform::None => mr_result_org,
    };

    if should_cache {
        query_result_cache.lock().await.insert(
            (encoded_query.to_string(), obfuscate, transform),
            result_string.clone(),
            Some(true_counts.clone()),
        );
    }

    record_search_event(metrics::SearchEvent {
        task_id: task.id.to_string(),
        from: task.from.to_string(),
        project: cql_flavour.clone(),
        flavour: flavour.to_string(),
        processing_ms: started.elapsed().as_millis() as u64,
        cached: false,
        status: "succeeded".into(),
        outcome: metrics::Outcome::Success.as_str().into(),
        criteria,
        result: Some(true_counts),
        ..Default::default()
    });

    let result = beam_result(task.to_owned(), result_string).unwrap_or_else(|e| {
        beam::beam_result::perm_failed(
            CONFIG.beam_app_id_long.clone(),
            vec![task.to_owned().from],
            task.to_owned().id,
            e.to_string(),
        )
    });

    Ok(result)
}

/// Logs a one-line summary of a search, and appends the full search event to
/// the configured metrics file, if any.
fn record_search_event(event: metrics::SearchEvent) {
    info!("{}", event.summary());
    if let Some(path) = &CONFIG.metrics_file {
        metrics::append_event(event, path);
    }
}

/// Whether a failed task took a route whose successful searches are recorded,
/// i.e. the CQL/AST route to Blaze in `process_task`. Failures on other routes
/// (health checks, exporter, LensQL, SQL) must not be recorded either, or
/// failure rates would be inflated. `query` is the task body parsed as a
/// CQL/AST query, if it parses.
fn is_monitored_failure(
    endpoint_type: EndpointType,
    metadata: &Metadata,
    query: Option<&Language>,
) -> bool {
    if matches!(
        metadata.project.as_str(),
        "focus-healthcheck" | "focus-metrics" | "exporter"
    ) || metadata.lensql_version.is_some()
    {
        return false;
    }
    match endpoint_type {
        // Every remaining task takes the CQL/AST route, even unparsable ones.
        EndpointType::Blaze => true,
        // Bodies that are not a CQL/AST query take the SQL route.
        EndpointType::BlazeAndSql => query.is_some(),
        _ => false,
    }
}

/// Records a failed monitored search without exposing the internal error.
///
/// Failure recording happens at the task-processing boundary, so this helper
/// reconstructs as much context as possible from the original task. On Blaze
/// sites, invalid payloads are still recorded, but naturally have no extracted
/// criteria; see `is_monitored_failure` for which failures are recorded.
pub(crate) fn record_failed_search(task: &BeamTask, processing_ms: u64, error: &str) {
    let metadata: Metadata = serde_json::from_value(task.metadata.clone()).unwrap_or(Metadata {
        project: "default_obfuscation".to_string(),
        task_type: None,
        transform: Transform::None,
        lensql_version: None,
    });
    let query = base64_decode(&task.body)
        .ok()
        .and_then(|data| serde_json::from_slice::<Language>(&data).ok());

    if !is_monitored_failure(CONFIG.endpoint_type, &metadata, query.as_ref()) {
        return;
    }

    let flavour = match CONFIG.endpoint_type {
        EndpointType::Blaze => CONFIG
            .cql_flavour
            .map(|flavour| flavour.name().to_string())
            .unwrap_or_else(|| metadata.project.clone()),
        EndpointType::BlazeAndSql => metadata
            .project
            .parse::<crate::flavours::Flavour>()
            .map(|flavour| flavour.name().to_string())
            .unwrap_or_else(|_| metadata.project.clone()),
        _ => metadata.project.clone(),
    };

    let criteria = query
        .and_then(|query| match query {
            Language::Ast(ast_query) => parse_blaze_query_payload_ast(&ast_query.payload).ok(),
            Language::Cql(_) => None,
        })
        .map(|ast| metrics::extract_criteria(&ast))
        .unwrap_or_default();

    record_search_event(metrics::SearchEvent {
        task_id: task.id.to_string(),
        from: task.from.to_string(),
        project: metadata.project,
        flavour,
        processing_ms,
        cached: false,
        status: "perm_failed".into(),
        outcome: metrics::Outcome::Failed.as_str().into(),
        error: Some(error.to_string()),
        criteria,
        result: None,
        ..Default::default()
    });
}

async fn run_intermediate_rep_query(
    task: &BeamTask,
    ast: ast::Ast,
) -> Result<BeamResult, FocusError> {
    let mut err = beam::beam_result::perm_failed(
        CONFIG.beam_app_id_long.clone(),
        vec![task.to_owned().from],
        task.to_owned().id,
        String::new(),
    );

    let mut intermediate_rep_result = intermediate_rep::post_ast(ast).await?;

    let provider_icon = CONFIG
        .provider_icon
        .clone()
        .unwrap_or(include_str!("../resources/default_provider_icon").to_string());

    intermediate_rep_result = intermediate_rep_result.replacen(
        '{',
        format!(r#"{{"provider_icon":"{}","#, provider_icon).as_str(),
        1,
    );

    let provider = CONFIG.provider.clone().unwrap_or_default();

    intermediate_rep_result = intermediate_rep_result.replacen(
        '{',
        format!(r#"{{"provider":"{}","#, provider).as_str(),
        1,
    );

    let result = beam_result(task.to_owned(), intermediate_rep_result).unwrap_or_else(|e| {
        err.body = beam_lib::RawString(e.to_string());
        err
    });

    Ok(result)
}

async fn run_eucaim_beacon_query(task: &BeamTask, ast: ast::Ast) -> Result<BeamResult, FocusError> {
    let mut err = beam::beam_result::perm_failed(
        CONFIG.beam_app_id_long.clone(),
        vec![task.to_owned().from],
        task.to_owned().id,
        String::new(),
    );

    let mut eucaim_beacon_result = eucaim_beacon::post_beacon_query(ast).await?;
    let mut response: EucaimResponse = serde_json::from_str(&eucaim_beacon_result)?;

    response.provider = CONFIG.provider.clone().unwrap_or_default();

    let provider_icon = CONFIG
        .provider_icon
        .clone()
        .unwrap_or(include_str!("../resources/default_provider_icon").to_string());

    response.provider_icon = provider_icon;

    let eucaim_beacon_result = serde_json::to_string(&response)?;

    let result = beam_result(task.to_owned(), eucaim_beacon_result).unwrap_or_else(|e| {
        err.body = beam_lib::RawString(e.to_string());
        err
    });

    Ok(result)
}

async fn run_eucaim_api_query(task: &BeamTask, ast: ast::Ast) -> Result<BeamResult, FocusError> {
    let mut err = beam::beam_result::perm_failed(
        CONFIG.beam_app_id_long.clone(),
        vec![task.to_owned().from],
        task.to_owned().id,
        String::new(),
    );

    let mut eucaim_api_query_result = eucaim_api::send_eucaim_api_query(ast).await?;

    let provider_icon = CONFIG
        .provider_icon
        .as_deref()
        .unwrap_or(include_str!("../resources/default_provider_icon"));

    eucaim_api_query_result = eucaim_api_query_result.replacen(
        '{',
        format!(r#"{{"provider_icon":"{}","#, provider_icon).as_str(),
        1,
    );

    let provider = CONFIG.provider.clone().unwrap_or_default();

    eucaim_api_query_result = eucaim_api_query_result.replacen(
        '{',
        format!(r#"{{"provider":"{}","#, provider).as_str(),
        1,
    );

    let result = beam_result(task.to_owned(), eucaim_api_query_result).unwrap_or_else(|e| {
        err.body = beam_lib::RawString(e.to_string());
        err
    });

    Ok(result)
}

async fn run_exporter_query(
    task: &BeamTask,
    body: &mut String,
    task_type: exporter::TaskType,
) -> Result<BeamResult, FocusError> {
    let mut err = beam::beam_result::perm_failed(
        CONFIG.beam_app_id_long.clone(),
        vec![task.to_owned().from],
        task.to_owned().id,
        String::new(),
    );

    let exporter_result = exporter::post_exporter_query(body, task_type).await?;

    let result = beam_result(task.to_owned(), exporter_result).unwrap_or_else(|e| {
        err.body = beam_lib::RawString(e.to_string());
        err
    });

    Ok(result)
}

fn replace_cql_library(mut query: CqlQuery) -> Result<CqlQuery, FocusError> {
    let old_data_value = &query.lib["content"][0]["data"];

    let old_data_string = old_data_value
        .as_str()
        .ok_or(FocusError::ParsingError(format!(
            "{} is not a valid library: Field .content[0].data not found.",
            query.lib
        )))?;

    let decoded_cql = util::base64_decode(old_data_string)?;

    let decoded_string = str::from_utf8(&decoded_cql)
        .map_err(|_| FocusError::ParsingError("CQL query was invalid".into()))?;

    match is_cql_tampered_with(decoded_string) {
        false => debug!("CQL not tampered with"),
        true => {
            debug!("CQL tampered with");
            return Err(FocusError::CQLTemperedWithError(
                "'define' keyword found in CQL".to_string(),
            ));
        }
    };

    let replaced_cql_str = util::replace_cql(decoded_string);
    let replaced_cql_str_base64 = BASE64.encode(replaced_cql_str);
    let new_data_value = serde_json::to_value(replaced_cql_str_base64)
        .expect("unable to turn base64 string into json value - this should not happen");

    let a = &mut query.lib["content"][0]["data"];
    *a = new_data_value;

    Ok(query)
}

fn beam_result(task: BeamTask, query_result: String) -> Result<BeamResult, FocusError> {
    let data = BASE64.encode(query_result.as_bytes());
    Ok(beam::beam_result::succeeded(
        CONFIG.beam_app_id_long.clone(),
        vec![task.from],
        task.id,
        data,
    ))
}

#[cfg(test)]
mod test {
    use super::*;

    const METADATA_STRING: &str = r#"{"project": "exliquid"}"#;
    const METADATA_STRING_EXPORTER: &str = r#"{"project": "exporter", "task_type": "EXECUTE"}"#;
    const BEACON_RESPONSE: &str = r#"{
    "collections": [
      {
        "name": "EUCAIM Breast Cancer DEMO",
        "id": "DemoDatasetBreast",
        "description": "Dataset with synthetic metadata for breast cancer",
        "ageRange": {
          "min": 19.1,
          "max": 94.7
        },
        "modalities": [
          "CT"
        ],
        "bodyParts": [
          "Chest",
          "Breast"
        ],
        "gender": [
          "Female",
          "Unspecified"
        ],
        "subjectsCount": 100,
        "studiesCount": 1,
        "datasetId": "DemoDatasetBreast"
      }
    ]
  }
"#;
    const EUCAIM_RESPONSE: &str = r#"{"collections":[{"age_range":{"min":19.1,"max":94.7},"body_parts":["Chest","Breast"],"description":"Dataset with synthetic metadata for breast cancer","gender":["Female","Unspecified"],"id":"DemoDatasetBreast","modalities":["CT"],"name":"EUCAIM Breast Cancer DEMO","studies_count":1,"subjects_count":100}],"total":{"studies_count":0,"subjects_count":0},"provider":"","provider_icon":""}"#;

    #[test]
    fn test_metadata_deserialization_default() {
        let metadata: Metadata = serde_json::from_str(METADATA_STRING).unwrap_or(Metadata {
            project: "default_obfuscation".to_string(),
            task_type: None,
            transform: Transform::None,
            lensql_version: None,
        });

        assert_eq!(metadata.task_type, None);
    }

    fn metadata(json: &str) -> Metadata {
        serde_json::from_str(json).unwrap()
    }

    fn ast_query() -> Language {
        serde_json::from_str(r#"{"lang": "ast", "payload": ""}"#).unwrap()
    }

    #[test]
    fn test_failure_on_blaze_search_route_is_monitored() {
        let bbmri = metadata(r#"{"project": "bbmri"}"#);
        assert!(is_monitored_failure(
            EndpointType::Blaze,
            &bbmri,
            Some(&ast_query())
        ));
        // Unparsable bodies on a Blaze site still took the search route.
        assert!(is_monitored_failure(EndpointType::Blaze, &bbmri, None));
        assert!(is_monitored_failure(
            EndpointType::BlazeAndSql,
            &bbmri,
            Some(&ast_query())
        ));
    }

    #[test]
    fn test_failure_off_search_route_is_not_monitored() {
        let bbmri = metadata(r#"{"project": "bbmri"}"#);
        // SQL tasks on a Blaze-and-SQL site
        assert!(!is_monitored_failure(
            EndpointType::BlazeAndSql,
            &bbmri,
            None
        ));
        // LensQL tasks
        let lensql = metadata(r#"{"project": "bbmri", "lensql_version": 1}"#);
        assert!(!is_monitored_failure(
            EndpointType::Blaze,
            &lensql,
            Some(&ast_query())
        ));
        // Internal projects
        for project in ["focus-healthcheck", "focus-metrics", "exporter"] {
            let internal = metadata(&format!(r#"{{"project": "{project}"}}"#));
            assert!(!is_monitored_failure(EndpointType::Blaze, &internal, None));
        }
        // Sites without Blaze
        assert!(!is_monitored_failure(
            EndpointType::Omop,
            &bbmri,
            Some(&ast_query())
        ));
    }

    #[test]
    fn test_metadata_deserialization_exporter() {
        let metadata: Metadata = serde_json::from_str(METADATA_STRING_EXPORTER).unwrap();

        assert_eq!(metadata.task_type, Some(exporter::TaskType::Execute));
    }

    #[test]
    fn test_eucaim_beacon_data_deserialization_serialization() {
        let response: EucaimResponse = serde_json::from_str(BEACON_RESPONSE).unwrap();
        let response_string = serde_json::to_string(&response).unwrap();

        assert_eq!(response_string, EUCAIM_RESPONSE);
    }
}
