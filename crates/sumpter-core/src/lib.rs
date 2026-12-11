//! Sumpter纯逻辑层:配置模型、路由、粘性调度、访问控制、协议桥接(纯函数部分)。
//! 对应 Swift 版 SumpterCore —— 无网络、无 UI、无平台依赖。

pub mod access;
pub mod bridge;
pub mod bridge_gemini;
pub mod bridge_in;
mod bridge_tools;
pub mod cache_read;
pub mod capability;
pub mod client_attribution;
pub mod client_identity;
pub mod client_registry;
pub mod config;
pub mod config_store;
pub mod events;
pub mod model_name;
pub mod request_policy;
pub mod responses_observation;
pub mod routing;
pub mod scheduler;
pub mod schema_normalize;
pub mod stream_terminal;
pub mod thinking_compat;
pub mod tool_loop;
pub mod warnings;

pub use capability::ModelCapability;
pub use config::{
    AppConfig, ContextMode, Endpoint, EndpointCatalog, EndpointProtocolMode, FeatureRule,
    FeatureRuleMatch, FeatureRuleTarget, ListenerConfig, ModelCatalogSettings, ModelMapping,
    ProviderProtocol, RequestKind, RetryPolicy, ThinkingMode, UserAgentMode, UserAgentRule,
    UserAgentSettings,
};
pub use model_name::ReasoningEffort;
pub use routing::{
    PlannedEndpoint, RequestPurpose, RouteMode, RoutePlan, RoutePlanError, RoutePlanner,
    RoutingRequest,
};

pub mod model_groups;
pub use model_groups::ModelGroupSchedulingStrategy;

pub mod diagnostic_capture;
