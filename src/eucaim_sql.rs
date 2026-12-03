use tracing::{error, trace};

use once_cell::sync::Lazy;
use std::collections::HashMap;

use crate::ast;
use crate::errors::FocusError;

pub static CRITERION_CATEGORY: Lazy<HashMap<&str, &u8>> = Lazy::new(|| {
    //0 - patient criterion, 1 - image_criterion
    let mut map: HashMap<&'static str, &'static u8> = HashMap::new();
    map.insert("SNOMEDCT263495000", &0);
    map.insert("SNOMEDCT439401001", &0);
    map.insert("RID10311", &1);
    map.insert("SNOMEDCT123037004", &1);
    map.insert("C25392", &1);

    map
});

pub static CRITERION_SNIPPET: Lazy<HashMap<&str, &str>> = Lazy::new(|| {
    let mut map: HashMap<&'static str, &'static str> = HashMap::new();
    map.insert("SNOMEDCT263495000", " (patient.patient_birth_sex IN (?)) ");
    map.insert("SNOMEDCT439401001", " (EXISTS (SELECT * FROM cancer_condition WHERE cancer_condition.patient_id = patient.patient_id AND cancer_condition_code IN (?))) ");
    map.insert("RID10311", " EXISTS (SELECT FROM image_series WHERE series_modality IN (?) AND image_series.study_uid = image_study.study_uid) ");
    map.insert("SNOMEDCT123037004", " EXISTS (SELECT FROM image_series WHERE series_body_site IN (?) AND image_series.study_uid = image_study.study_uid) ");
    map.insert("C25392", " EXISTS (SELECT FROM image_series WHERE series_manufacturer_name IN (?) AND image_series.study_uid = image_study.study_uid) ");

    map
});

//TODO coordinate with providers writing their own mediators to do this elegantly
pub static CRITERION: Lazy<HashMap<&str, &str>> = Lazy::new(|| {
    let mut map: HashMap<&'static str, &'static str> = HashMap::new();
    map.insert("SNOMEDCT248153007", "COM1001366");
    map.insert("SNOMEDCT248152002", "COM1000177");
    map.insert("SNOMEDCT74964007", ""); //can't find it in concepts
    map.insert("SNOMEDCT261665006", "COM1001289");
    map.insert("SNOMEDCT363406005", "CLIN1000057"); // colon cancer
    map.insert("SNOMEDCT254837009", "CLIN1000060"); // breast cancer
    map.insert("SNOMEDCT363358000", "CLIN1000065"); // lung cancer
    map.insert("SNOMEDCT363484005", "CLIN1000087"); // pelvis cancer
    map.insert("SNOMEDCT399068003", "CLIN1000075"); // prostate cancer
    map.insert("RID10312", "IMG1000038"); // MR
    map.insert("RID10337", "IMG1004451"); // PET
    map.insert("RID10334", "IMG1004450"); // SPECT
    map.insert("RID10321", "IMG1000026"); // CT
    map.insert("SNOMEDCT76752008", "BP1000136");
    map.insert("SNOMEDCT71854001", "BP1000257");
    map.insert("SNOMEDCT39607008", "BP1000113");
    map.insert("SNOMEDCT12921003", "BP1000092");
    map.insert("SNOMEDCT41216001", "BP1000021");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000173", "BP1000173");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000067", "BP1000067");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000145", "BP1000145");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000171", "BP1000171");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000120", "BP1000120");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000075", "BP1000075");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000105", "BP1000105");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000121", "BP1000121");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.BP1000077", "BP1000077");
    map.insert("C200140", "IMG1000044"); // Siemens
    map.insert("birnlex_3066", "IMG1000044"); // Siemens
    map.insert("birnlex_12833", "IMG1000047"); // GE
    map.insert("birnlex_3065", "IMG1000046"); // Philips
    map.insert("birnlex_3067", "IMG1000045"); // Toshiba
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000052", "IMG1000052");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000051", "IMG1000051");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000050", "IMG1000050");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000055", "IMG1000055");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000049", "IMG1000049");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000060", "IMG1000060");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000057", "IMG1000057");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000048", "IMG1000048");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000053", "IMG1000053");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000056", "IMG1000056");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000058", "IMG1000058");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000059", "IMG1000059");
    map.insert("EUCAIM_Hyper-Ontology_V1.0.IMG1000054", "IMG1000054");
    map
});

pub fn build_eucaim_sql_query(ast: ast::Ast) -> Result<String, FocusError> {
    const BEFORE_IMAGE_CRITERIA: &str = r#"SELECT dataset.dataset_id id, dataset.dataset_title name, dataset.dataset_description description, COUNT(patient.*)::int4 subjects_count, COALESCE(SUM ((SELECT COUNT(image_study.*) FROM procedure JOIN image_study ON procedure.procedure_id = image_study.procedure_id JOIN cancer_condition on procedure.cancer_condition_id = cancer_condition.cancer_condition_id WHERE TRUE "#;
    const BETWEEN_CRITERIA: &str = r#" GROUP BY cancer_condition.patient_id HAVING cancer_condition.patient_id = patient.patient_id)), 0)::int4 studies_count FROM dataset JOIN patient ON patient.dataset_id = dataset.dataset_id WHERE TRUE "#;
    const AFTER_PATIENT_CRITERIA: &str = r#" GROUP BY patient.dataset_id, dataset.dataset_id, dataset.dataset_title, dataset.dataset_description;"#;

    let mut criteria: HashMap<u8, String> = HashMap::new(); // 0 - patient criteria; 1 - image criteria
    criteria.insert(0, "".to_string());
    criteria.insert(1, "".to_string());

    let children = ast.ast.children;

    if children.len() > 1 {
        error!("Too many children! AND/OR queries not supported."); // I'm just gonna do it like this for now because if more subqueries we lose providers that use the API as well
        return Err(FocusError::EucaimQueryGenerationError);
    }

    for child in children {
        // will be either 0 or 1
        match child {
            ast::Child::Operation(operation) => {
                if operation.operand == ast::Operand::Or {
                    error!("OR found as first level operator");
                    return Err(FocusError::EucaimQueryGenerationError);
                }
                for grandchild in operation.children {
                    match grandchild {
                        ast::Child::Operation(operation) => {
                            if operation.operand == ast::Operand::And {
                                error!("AND found as second level operator");
                                return Err(FocusError::EucaimQueryGenerationError);
                            }
                            let greatgrandchildren = operation.children;
                            if greatgrandchildren.len() > 1 {
                                error!("Too many children! OR operator between criteria of the same type not supported.");
                                return Err(FocusError::EucaimQueryGenerationError);
                            }

                            for greatgrandchild in greatgrandchildren {
                                match greatgrandchild {
                                    ast::Child::Operation(_) => {
                                        error!(
                                            "Search tree has too many levels. Query not supported"
                                        );
                                        return Err(FocusError::EucaimQueryGenerationError);
                                    }
                                    ast::Child::Condition(condition) => {
                                        let category_maybe =
                                            CRITERION_CATEGORY.get(&(condition.key).as_str());
                                        if let Some(category) = category_maybe {
                                            let category_index = **category;
                                            let snippet_maybe =
                                                CRITERION_SNIPPET.get(&(condition.key).as_str());
                                            if let Some(snippet) = snippet_maybe {
                                                match condition.value {
                                                    ast::ConditionValue::String(value) => {
                                                        let criterion_maybe =
                                                            CRITERION.get(&(value).as_str());
                                                        if let Some(criterion) = criterion_maybe {
                                                            let crit_maybe =
                                                                criteria.get(&category_index);
                                                            if let Some(crit) = crit_maybe {
                                                                let mut new_crit: String =
                                                                    (*(crit.clone())).to_string();
                                                                if crit.len() > 0 {
                                                                    new_crit = new_crit + " AND ";
                                                                }
                                                                new_crit = new_crit
                                                                    + snippet
                                                                        .replace(
                                                                            "?",
                                                                            format!(
                                                                                "'{}'",
                                                                                criterion
                                                                            )
                                                                            .as_str(),
                                                                        )
                                                                        .as_str();
                                                                criteria.insert(
                                                                    category_index,
                                                                    new_crit,
                                                                );
                                                            }
                                                        }
                                                    }
                                                    ast::ConditionValue::StringArray(
                                                        string_array,
                                                    ) => {
                                                        let mut in_parameter = "".to_string();
                                                        for value in string_array {
                                                            let criterion_maybe =
                                                                CRITERION.get(&(value).as_str());

                                                            if let Some(criterion) = criterion_maybe
                                                            {
                                                                if !in_parameter.is_empty() {
                                                                    in_parameter =
                                                                        in_parameter + ",";
                                                                }
                                                                in_parameter = in_parameter
                                                                    + "'"
                                                                    + criterion
                                                                    + "'";
                                                            }
                                                        }
                                                        if !in_parameter.is_empty() {
                                                            let crit_maybe =
                                                                criteria.get(&category_index);
                                                            if let Some(crit) = crit_maybe {
                                                                let mut new_crit: String =
                                                                    (*(crit.clone())).to_string();
                                                                if crit.len() > 0 {
                                                                    new_crit = new_crit + " AND ";
                                                                }
                                                                new_crit = new_crit
                                                                    + snippet
                                                                        .replace(
                                                                            "?",
                                                                            format!(
                                                                                "'{}'",
                                                                                in_parameter
                                                                            )
                                                                            .as_str(),
                                                                        )
                                                                        .as_str();
                                                                criteria.insert(
                                                                    category_index,
                                                                    new_crit,
                                                                );
                                                            }
                                                        }
                                                    }

                                                    _ => {
                                                        error!("The only supported condition value type is string");
                                                        return Err(
                                                            FocusError::EucaimQueryGenerationError,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        ast::Child::Condition(_) => {
                            // must be operation
                            error!("Condition found as second level child");
                            return Err(FocusError::EucaimQueryGenerationError);
                        }
                    }
                }
            }
            ast::Child::Condition(_) => {
                // must be operation
                error!("Condition found as first level child");
                return Err(FocusError::EucaimQueryGenerationError);
            }
        }
    }

    let mut patient_criteria = criteria.get(&0).cloned().unwrap_or_default();
    if patient_criteria.len() > 0 {
        patient_criteria = " AND (".to_string() + patient_criteria.as_str() + ")";
    }
    let mut image_criteria = criteria.get(&1).cloned().unwrap_or_default();
    if image_criteria.len() > 0 {
        image_criteria = " AND (".to_string() + image_criteria.as_str() + ")";
    }

    let sql = BEFORE_IMAGE_CRITERIA.to_string()
        + image_criteria.as_str()
        + BETWEEN_CRITERIA
        + patient_criteria.as_str()
        + AFTER_PATIENT_CRITERIA;

    trace!("{}", &sql);
    Ok(sql)
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions;

    const EMPTY: &str =
        r#"{"ast":{"children":[],"operand":"OR"}, "id":"a6f1ccf3-ebf1-424f-9d69-4e5d135f2340"}"#;

    const SQL_NO_CRITERIA_SELECTED: &str = r#"SELECT dataset.dataset_id id, dataset.dataset_title name, dataset.dataset_description description, COUNT(patient.*)::int4 subjects_count, COALESCE(SUM ((SELECT COUNT(image_study.*) FROM procedure JOIN image_study ON procedure.procedure_id = image_study.procedure_id JOIN cancer_condition on procedure.cancer_condition_id = cancer_condition.cancer_condition_id WHERE TRUE  GROUP BY cancer_condition.patient_id HAVING cancer_condition.patient_id = patient.patient_id)), 0)::int4 studies_count FROM dataset JOIN patient ON patient.dataset_id = dataset.dataset_id WHERE TRUE  GROUP BY patient.dataset_id, dataset.dataset_id, dataset.dataset_title, dataset.dataset_description;"#;

    const JUST_RIGHT: &str = r#"{"ast":{"children":[{"children":[{"children":[{"key":"SNOMEDCT263495000","system":"","type":"EQUALS","value":"SNOMEDCT248153007"}],"operand":"OR"},{"children":[{"key":"SNOMEDCT439401001","system":"urn:snomed-org/sct","type":"EQUALS","value":"SNOMEDCT399068003"}],"operand":"OR"},{"children":[{"key":"RID10311","system":"urn:oid:2.16.840.1.113883.6.256","type":"EQUALS","value":"RID10312"}],"operand":"OR"},{"children":[{"key":"SNOMEDCT123037004","system":"urn:snomed-org/sct","type":"EQUALS","value":"SNOMEDCT76752008"}],"operand":"OR"},{"children":[{"key":"C25392","system":"http://bioontology.org/projects/ontologies/birnlex","type":"EQUALS","value":"birnlex_3065"}],"operand":"OR"}],"operand":"AND"}],"operand":"OR"},"id":"66b8bbf4-ded2-4f94-87ab-3a3ca2f4edc0__search__66b8bbf4-ded2-4f94-87ab-3a3ca2f4edc0"}"#;

    const JUST_RIGHT_SQL: &str = r#"SELECT dataset.dataset_id id, dataset.dataset_title name, dataset.dataset_description description, COUNT(patient.*)::int4 subjects_count, COALESCE(SUM ((SELECT COUNT(image_study.*) FROM procedure JOIN image_study ON procedure.procedure_id = image_study.procedure_id JOIN cancer_condition on procedure.cancer_condition_id = cancer_condition.cancer_condition_id WHERE TRUE  AND ( EXISTS (SELECT FROM image_series WHERE series_modality IN ('IMG1000038') AND image_series.study_uid = image_study.study_uid)  AND  EXISTS (SELECT FROM image_series WHERE series_body_site IN ('BP1000136') AND image_series.study_uid = image_study.study_uid)  AND  EXISTS (SELECT FROM image_series WHERE series_manufacturer_name IN ('IMG1000046') AND image_series.study_uid = image_study.study_uid) ) GROUP BY cancer_condition.patient_id HAVING cancer_condition.patient_id = patient.patient_id)), 0)::int4 studies_count FROM dataset JOIN patient ON patient.dataset_id = dataset.dataset_id WHERE TRUE  AND ( (patient.patient_birth_sex IN ('COM1001366'))  AND  (EXISTS (SELECT * FROM cancer_condition WHERE cancer_condition.patient_id = patient.patient_id AND cancer_condition_code IN ('CLIN1000075'))) ) GROUP BY patient.dataset_id, dataset.dataset_id, dataset.dataset_title, dataset.dataset_description;"#;

    const TOO_MUCH: &str = r#"{"ast":{"children":[{"children":[{"children":[{"key":"SNOMEDCT263495000","system":"","type":"EQUALS","value":"SNOMEDCT248153007"},{"key":"SNOMEDCT263495000","system":"","type":"EQUALS","value":"SNOMEDCT248152002"}],"operand":"OR"},{"children":[{"key":"SNOMEDCT439401001","system":"urn:snomed-org/sct","type":"EQUALS","value":"SNOMEDCT399068003"},{"key":"SNOMEDCT439401001","system":"urn:snomed-org/sct","type":"EQUALS","value":"SNOMEDCT254837009"}],"operand":"OR"},{"children":[{"key":"RID10311","system":"urn:oid:2.16.840.1.113883.6.256","type":"EQUALS","value":"RID10312"},{"key":"RID10311","system":"urn:oid:2.16.840.1.113883.6.256","type":"EQUALS","value":"RID10337"}],"operand":"OR"},{"children":[{"key":"SNOMEDCT123037004","system":"urn:snomed-org/sct","type":"EQUALS","value":"SNOMEDCT76752008"},{"key":"SNOMEDCT123037004","system":"urn:snomed-org/sct","type":"EQUALS","value":"SNOMEDCT41216001"}],"operand":"OR"},{"children":[{"key":"C25392","system":"http://bioontology.org/projects/ontologies/birnlex","type":"EQUALS","value":"birnlex_3065"},{"key":"C25392","system":"http://bioontology.org/projects/ontologies/birnlex","type":"EQUALS","value":"birnlex_3067"}],"operand":"OR"}],"operand":"AND"}],"operand":"OR"},"id":"c57e075c-19de-4c5a-ba9c-b8f697a98dfc__search__c57e075c-19de-4c5a-ba9c-b8f697a98dfc"}"#;

    #[test]
    fn test_build_sql_empty() {
        let sql = build_eucaim_sql_query(serde_json::from_str(EMPTY).unwrap()).unwrap();
        pretty_assertions::assert_eq!(sql, SQL_NO_CRITERIA_SELECTED);
    }

    #[test]
    fn test_build_sql_just_right() {
        let sql = build_eucaim_sql_query(serde_json::from_str(JUST_RIGHT).unwrap()).unwrap();
        pretty_assertions::assert_eq!(sql, JUST_RIGHT_SQL);
    }

    #[test]
    fn test_build_sql_too_much() {
        assert!(build_eucaim_sql_query(serde_json::from_str(TOO_MUCH).unwrap(),).is_err());
    }
}
