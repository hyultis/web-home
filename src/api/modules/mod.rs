use std::collections::HashMap;
use leptos::prelude::{FromServerFnError, ServerFnErrorErr};
use leptos::server;
use leptos::server_fn::codec::JsonEncoding;
use serde::{Deserialize, Serialize};
use crate::api::modules::components::{ApiModulesID, ModuleContent, ModuleID};

pub mod components;
#[cfg(feature = "ssr")]
pub mod helper;

#[cfg(feature = "ssr")]
use crate::api::modules::helper::helper_retrieveMissingModule;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ModuleApiError
{
	AUTH_REQUIRED,
	NOT_FOUND,
	QUOTA_REACHED,
	SERVER_ERROR,
}

impl ModuleApiError
{
	#[cfg(feature = "ssr")]
	fn fromUserBackError(error: crate::api::login::user_back::UserBackHelperError) -> Self
	{
		use crate::api::login::user_back::UserBackHelperError;
		use Htrace::components::level::Level;
		use Htrace::HTrace;

		return match error
		{
			UserBackHelperError::LoginError(_) => Self::AUTH_REQUIRED,
			UserBackHelperError::CredentialRotationInProgress => Self::SERVER_ERROR,
			error =>
			{
				HTrace!((Level::ERROR) "module API user resolution failed: {:?}", error);
				Self::SERVER_ERROR
			},
		};
	}

	#[cfg(feature = "ssr")]
	fn fromModuleError(error: crate::api::modules::components::ModuleErrors) -> Self
	{
		use Htrace::components::level::Level;
		use Htrace::HTrace;

		if (matches!(error,crate::api::modules::components::ModuleErrors::QuotaReached))
		{
			return Self::QUOTA_REACHED;
		}
		HTrace!((Level::ERROR) "module API persistence failed: {:?}", error);
		return Self::SERVER_ERROR;
	}
}

impl FromServerFnError for ModuleApiError
{
	type Encoder = JsonEncoding;

	fn from_server_fn_error(_value: ServerFnErrorErr) -> Self
	{
		return Self::SERVER_ERROR;
	}
}

#[derive(Serialize, Deserialize)]
pub enum ModuleReturnUpdate
{
	OK,
	OUTDATED(ModuleContent)
}


/// api function that update one module content based on ModuleID and their last fetch
#[server]
pub async fn API_module_update(content: ModuleContent, overwrite:bool) -> Result<ModuleReturnUpdate, ModuleApiError>
{
	use crate::api::login::user_back::AuthenticatedUser;
	use crate::api::modules::components::ModuleErrors;
	let mut mutation = AuthenticatedUser::mutation_begin().await.map_err(ModuleApiError::fromUserBackError)?;
	let config = mutation.config_getMut();
	let mut content = content;
	ModuleContent::batch_validate(config,std::slice::from_ref(&content)).map_err(ModuleApiError::fromModuleError)?;

	match content.update(config,overwrite) {
		Ok(_) => {}
		Err(ModuleErrors::SavedIsNewer) => { // never send if overwrite is true
			if content.retrieve(config).is_ok() {
				return Ok(ModuleReturnUpdate::OUTDATED(content));
			}
		},
		Err(err) => return Err(ModuleApiError::fromModuleError(err)),
	}

	return Ok(ModuleReturnUpdate::OK);
}

/// Atomically creates or updates one opaque module only when its persisted state still matches the client base.
/// `i64::MIN` represents an expected absence and never matches an existing module.
#[server]
pub async fn API_module_updateIfCurrent(
	content: ModuleContent,
	expectedTimestamp: i64,
) -> Result<ModuleReturnUpdate,ModuleApiError>
{
	use crate::api::login::user_back::AuthenticatedUser;
	use crate::api::modules::components::ModuleErrors;
	let mut mutation = AuthenticatedUser::mutation_begin().await.map_err(ModuleApiError::fromUserBackError)?;
	let config = mutation.config_getMut();
	ModuleContent::batch_validate(config,std::slice::from_ref(&content)).map_err(ModuleApiError::fromModuleError)?;
	let mut current = ModuleContent::newFromName(&content.id);
	match current.retrieve(config)
	{
		Ok(()) => {},
		Err(ModuleErrors::Empty) if expectedTimestamp == i64::MIN => {
			if (content.timestamp <= 0)
			{
				return Err(ModuleApiError::SERVER_ERROR);
			}
			return content.update(config,false)
				.map(|_| ModuleReturnUpdate::OK)
				.map_err(ModuleApiError::fromModuleError);
		},
		Err(ModuleErrors::Empty) => return Err(ModuleApiError::NOT_FOUND),
		Err(error) => return Err(ModuleApiError::fromModuleError(error)),
	}
	if (current.timestamp != expectedTimestamp)
	{
		return Ok(ModuleReturnUpdate::OUTDATED(current));
	}
	if (content.typeModule != current.typeModule || content.timestamp <= expectedTimestamp)
	{
		return Err(ModuleApiError::SERVER_ERROR);
	}
	match content.update(config,false)
	{
		Ok(()) => return Ok(ModuleReturnUpdate::OK),
		Err(ModuleErrors::SavedIsNewer) => return Ok(ModuleReturnUpdate::OUTDATED(current)),
		Err(error) => return Err(ModuleApiError::fromModuleError(error)),
	}
}

/// api function that updates module content based on ModuleID and their last fetch
#[server]
pub async fn API_modules_update(contents: Vec<ModuleContent>, overwrite:bool) -> Result<HashMap<ModuleID,ModuleReturnUpdate>, ModuleApiError>
{
	use crate::api::login::user_back::AuthenticatedUser;
	use crate::api::modules::components::ModuleErrors;
	let mut mutation = AuthenticatedUser::mutation_begin().await.map_err(ModuleApiError::fromUserBackError)?;
	let config = mutation.config_getMut();
	let mut returning = HashMap::new();
	ModuleContent::batch_validate(config,&contents).map_err(ModuleApiError::fromModuleError)?;

	for mut content in contents {
		match content.update(config,overwrite) {
			Ok(_) => {}
			Err(ModuleErrors::SavedIsNewer) => { // never send if overwrite is true
				if content.retrieve(config).is_ok() {
					returning.insert(content.id.clone(), ModuleReturnUpdate::OUTDATED(content));
				}
			},
			Err(err) => return Err(ModuleApiError::fromModuleError(err)),
		}
	}

	return Ok(returning);
}

#[derive(Serialize, Deserialize)]
pub enum ModuleReturnRetrieve
{
	SAME,
	UPDATED(ModuleContent),
}

/// api function that retrieve one module content based on ModuleID and their last fetch
#[server]
pub async fn API_module_retrieve(moduleData: ApiModulesID) -> Result<ModuleReturnRetrieve, ModuleApiError>
{
	use crate::api::login::user_back::AuthenticatedUser;
	use crate::api::modules::components::ModuleErrors;
	use Htrace::HTrace;

	let (_,config) = AuthenticatedUser::currentWithConfig().await.map_err(ModuleApiError::fromUserBackError)?;

	let mut content = ModuleContent::newFromName(&moduleData.key);
	match content.retrieve(&config) {
		Ok(_) => {
			HTrace!("API_module_retrieve timestamp {} > {} = {}",content.timestamp,moduleData.timestamp,content.timestamp > moduleData.timestamp);
			if(content.timestamp > moduleData.timestamp)
			{
				return Ok(ModuleReturnRetrieve::UPDATED(content));
			}
		}
		Err(ModuleErrors::Empty) => {},
		Err(err) => return Err(ModuleApiError::fromModuleError(err)),
	}

	return Ok(ModuleReturnRetrieve::SAME);
}

/// api function that retrieves module content based on ModuleID and their last fetch
#[server]
pub async fn API_modules_retrieve(modulesData: Vec<ApiModulesID>) -> Result<HashMap<ModuleID,ModuleReturnRetrieve>, ModuleApiError>
{
	use crate::api::login::user_back::AuthenticatedUser;
	use crate::api::modules::components::ModuleErrors;
	let (_,config) = AuthenticatedUser::currentWithConfig().await.map_err(ModuleApiError::fromUserBackError)?;
	let mut returning = HashMap::new();

	for moduleData in modulesData.iter() {
		let mut content = ModuleContent::newFromName(&moduleData.key);
		match content.retrieve(&config) {
			Ok(_) => {
				if(content.timestamp > moduleData.timestamp)
				{
					returning.insert(moduleData.key.clone(), ModuleReturnRetrieve::UPDATED(content));
				}
			}
			Err(ModuleErrors::Empty) => {},
			Err(err) => return Err(ModuleApiError::fromModuleError(err)),
		}
	}

	let missing_module = helper_retrieveMissingModule(&config, modulesData.iter().map(|e| &e.key).cloned().collect::<Vec<_>>())?;
	returning.extend(missing_module);
	return Ok(returning);
}

/// api function that retrieves module that a missing from the `modules` var
#[server]
pub async fn API_module_retrieveMissingModule(#[server(default)] modules: Vec<ModuleID>) -> Result<HashMap<ModuleID,ModuleReturnRetrieve>, ModuleApiError>
{
	use crate::api::login::user_back::AuthenticatedUser;
	let (_,config) = AuthenticatedUser::currentWithConfig().await.map_err(ModuleApiError::fromUserBackError)?;

	let missing_module = helper_retrieveMissingModule(&config,modules)?;
	return Ok(missing_module);
}


/// remove a specific module
#[server]
pub async fn API_module_remove(moduleName: ModuleID) -> Result<(), ModuleApiError>
{
	use crate::api::login::user_back::AuthenticatedUser;
	let mut mutation = AuthenticatedUser::mutation_begin().await.map_err(ModuleApiError::fromUserBackError)?;

	return match ModuleContent::remove(mutation.config_getMut(), moduleName) {
		true => Ok(()),
		false => Err(ModuleApiError::NOT_FOUND)
	};
}
