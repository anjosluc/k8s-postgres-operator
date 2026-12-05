//! Headless, primary and metrics Services.

use std::collections::BTreeMap;

use k8s_openapi::{
    api::core::v1::{Service, ServicePort, ServiceSpec},
    apimachinery::pkg::util::intstr::IntOrString,
};

use super::{
    child_metadata, headless_service_name, labels, metrics_service_name, owner_name,
    primary_service_name, METRICS_PORT, METRICS_PORT_NAME, POSTGRES_PORT_NAME,
};
use crate::api::PostgresCluster;
use crate::pgconfig::POSTGRES_PORT;

/// `<name>-headless`: every pod, used for stable pod DNS and as the
/// StatefulSet's governing service.
pub fn headless_service(cluster: &PostgresCluster) -> Service {
    service(
        cluster,
        &headless_service_name(owner_name(cluster)),
        labels::common_labels(owner_name(cluster)),
        POSTGRES_PORT_NAME,
        POSTGRES_PORT,
        Some("None".to_string()),
    )
}

/// `<name>`: the client entry point. Only the pod the reconciler labelled
/// `primary` receives traffic.
pub fn primary_service(cluster: &PostgresCluster) -> Service {
    service(
        cluster,
        &primary_service_name(owner_name(cluster)),
        labels::labels_with_role(owner_name(cluster), labels::ROLE_PRIMARY),
        POSTGRES_PORT_NAME,
        POSTGRES_PORT,
        None,
    )
}

/// `<name>-metrics`: scrape endpoint of the exporter sidecar. Built on demand;
/// the reconciler only applies it while `spec.metrics.enabled`.
pub fn metrics_service(cluster: &PostgresCluster) -> Service {
    service(
        cluster,
        &metrics_service_name(owner_name(cluster)),
        labels::common_labels(owner_name(cluster)),
        METRICS_PORT_NAME,
        METRICS_PORT,
        None,
    )
}

fn service(
    cluster: &PostgresCluster,
    name: &str,
    selector: BTreeMap<String, String>,
    port_name: &str,
    port: i32,
    cluster_ip: Option<String>,
) -> Service {
    Service {
        metadata: child_metadata(cluster, name),
        spec: Some(ServiceSpec {
            selector: Some(selector),
            cluster_ip,
            ports: Some(vec![ServicePort {
                name: Some(port_name.to_string()),
                port,
                target_port: Some(IntOrString::Int(port)),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selectors(service: &Service) -> BTreeMap<String, String> {
        service
            .spec
            .as_ref()
            .and_then(|spec| spec.selector.clone())
            .expect("a selector")
    }

    fn ports(service: &Service) -> Vec<(String, i32, Option<i32>, IntOrString)> {
        service
            .spec
            .as_ref()
            .and_then(|spec| spec.ports.clone())
            .expect("ports")
            .into_iter()
            .map(|p| {
                (
                    p.name.expect("port name"),
                    p.port,
                    p.node_port,
                    p.target_port.expect("target port"),
                )
            })
            .collect()
    }

    #[test]
    fn headless_service_selects_every_pod_without_a_virtual_ip() {
        let service = headless_service(&crate::fixtures::cluster());
        assert_eq!(service.metadata.name.as_deref(), Some("orders-headless"));
        assert_eq!(service.metadata.namespace.as_deref(), Some("shop"));
        assert_eq!(
            service.metadata.owner_references,
            Some(vec![labels::owner_reference(
                "orders",
                "9b1deb4d-3b77-4ade-9dbe-0b37c1629999"
            )])
        );
        assert_eq!(
            selectors(&service),
            labels::common_labels("orders"),
            "every pod of the cluster"
        );
        assert_eq!(
            service.spec.as_ref().expect("spec").cluster_ip.as_deref(),
            Some("None")
        );
        assert_eq!(
            ports(&service),
            vec![("postgres".to_string(), 5432, None, IntOrString::Int(5432))]
        );
    }

    #[test]
    fn primary_service_selects_the_primary_pod() {
        let service = primary_service(&crate::fixtures::cluster());
        assert_eq!(service.metadata.name.as_deref(), Some("orders"));
        assert_eq!(
            selectors(&service).get(labels::LABEL_ROLE),
            Some(&"primary".to_string())
        );
        assert_eq!(
            selectors(&service),
            labels::labels_with_role("orders", labels::ROLE_PRIMARY)
        );
        assert_eq!(service.spec.as_ref().expect("spec").cluster_ip, None);
        assert_eq!(
            ports(&service),
            vec![("postgres".to_string(), 5432, None, IntOrString::Int(5432))]
        );
    }

    #[test]
    fn metrics_service_exposes_the_exporter_port() {
        let service = metrics_service(&crate::fixtures::cluster());
        assert_eq!(service.metadata.name.as_deref(), Some("orders-metrics"));
        assert_eq!(selectors(&service), labels::common_labels("orders"));
        assert_eq!(
            ports(&service),
            vec![("metrics".to_string(), 9187, None, IntOrString::Int(9187))]
        );
    }
}
