use serde::{Deserialize, Serialize};


#[derive(Serialize, Deserialize, Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[serde(transparent)]
pub struct ModuleID
{
	pub id: String,
}

impl ModuleID
{
	#[cfg(feature = "ssr")]
	const MAXIMUM_BYTES: usize = 512;

	#[cfg(feature = "ssr")]
	pub fn new() -> Self
	{
		Self {
			id: "".to_string(),
		}
	}
	#[cfg(not(feature = "ssr"))]
	pub fn new() -> Self
	{
		Self {
			id: uuid::Uuid::new_v4().to_string(),
		}
	}

	/// The id is one segment of a configuration path: a separator would create nested levels,
	/// which the configuration store walks recursively.
	#[cfg(feature = "ssr")]
	pub(crate) fn isValid(&self) -> bool
	{
		return !self.id.is_empty()
			&& self.id.len() <= Self::MAXIMUM_BYTES
			&& !self.id.chars().any(|character| character == '/' || character.is_control());
	}
}

impl Default for ModuleID
{
	fn default() -> Self {
		Self::new()
	}
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ApiModulesID
{
	pub key: ModuleID,
	pub timestamp: i64,
}

#[cfg(feature = "ssr")]
#[derive(Debug)]
pub enum ModuleErrors
{
	ConfigError(Hconfig::Errors),
	SavedIsNewer,
	InvalidId,
	QuotaReached,
	Empty
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ModuleContent
{
	// name of the content or child content
	pub id: ModuleID,
	// name of the content or child content
	pub typeModule: String,
	// timestamp of the last update of the content or child content
	pub timestamp: i64,
	// content (crypted)
	pub content: String,
	pub pos: [i32; 2],
	pub size: [u32; 2],
	#[serde(default)]
	pub depth: u32,
}

impl Default for ModuleContent
{
	fn default() -> Self {
		Self {
			id: ModuleID::new(),
			typeModule: "".to_string(),
			timestamp: 0,
			content: "".to_string(),
			pos: [0,0],
			size: [0,0],
			depth: 0,
		}
	}
}

impl ModuleContent
{
	#[cfg(feature = "ssr")]
	const ACCOUNT_MODULE_MAXIMUM: usize = 256;
	/// Same total as the password rotation, which has to send every module back at once.
	#[cfg(feature = "ssr")]
	const ACCOUNT_CONTENT_MAXIMUM_BYTES: usize = 64 * 1024 * 1024;

	pub fn new(name: ModuleID,typeModule: String) -> Self
	{
		Self {
			id: name,
			typeModule,
			..Default::default()
		}
	}

	pub fn newFromName(name: &ModuleID) -> Self
	{
		Self {
			id: name.clone(),
			..Default::default()
		}
	}

	/// Must be called before the first write: a rejected batch must not be partially saved.
	/// An account already above a limit can still update its modules as long as it does not grow.
	#[cfg(feature = "ssr")]
	pub(crate) fn batch_validate(config: &Hconfig::HConfig::HConfig, contents: &[Self]) -> Result<(), ModuleErrors>
	{
		use std::collections::HashMap;
		use Hconfig::tinyjson::JsonValue;

		if (contents.iter().any(|content| !content.id.isValid()))
		{
			return Err(ModuleErrors::InvalidId);
		}

		let mut sizes = HashMap::new();
		if let Some(JsonValue::Object(ref modules)) = config.value_get("modules")
		{
			for (id,module) in modules
			{
				let size = match module
				{
					JsonValue::Object(module) => match module.get("content")
					{
						Some(JsonValue::String(content)) => content.len(),
						_ => 0,
					},
					_ => 0,
				};
				sizes.insert(id.clone(),size);
			}
		}
		let countBefore = sizes.len();
		let bytesBefore = sizes.values().sum::<usize>();
		for content in contents
		{
			sizes.insert(content.id.id.clone(),content.content.len());
		}
		let bytes = sizes.values().sum::<usize>();
		if ((sizes.len() > Self::ACCOUNT_MODULE_MAXIMUM && sizes.len() > countBefore)
			|| (bytes > Self::ACCOUNT_CONTENT_MAXIMUM_BYTES && bytes > bytesBefore))
		{
			return Err(ModuleErrors::QuotaReached);
		}
		return Ok(());
	}

	#[cfg(feature = "ssr")]
	pub fn update(&self, config: &mut Hconfig::HConfig::HConfig,overwrite: bool) -> Result<(), ModuleErrors>
	{
		use std::collections::HashMap;
		use Hconfig::tinyjson::JsonValue;
		use Htrace::HTrace;

		if (!self.id.isValid())
		{
			return Err(ModuleErrors::InvalidId);
		}
		let mut moduleRoot = config.value_get_mut(&self.getModulePath());
		let lasttimestamp = match moduleRoot.as_mut()
		{
			Some(JsonValue::Object(content)) => Self::timestamp_getFromValue(content.get("timestamp")),
			_ => 0,
		};
		drop(moduleRoot);

		if(!overwrite && lasttimestamp >= self.timestamp)
		{
			return Err(ModuleErrors::SavedIsNewer);
		}

		let mut content = HashMap::new();
		HTrace!("self.timestamp update for {:?} : {}",self.id,self.timestamp);
		content.insert("timestamp".to_string(), JsonValue::String(self.timestamp.to_string()));
		content.insert("content".to_string(), JsonValue::String(self.content.clone()));
		content.insert("type".to_string(), JsonValue::String(self.typeModule.clone()));
		content.insert("posX".to_string(), JsonValue::Number(self.pos[0] as f64));
		content.insert("posY".to_string(), JsonValue::Number(self.pos[1] as f64));
		content.insert("sizeX".to_string(), JsonValue::Number(self.size[0] as f64));
		content.insert("sizeY".to_string(), JsonValue::Number(self.size[1] as f64));
		content.insert("depth".to_string(), JsonValue::Number(self.depth as f64));

		config.value_set(&self.getModulePath(),JsonValue::Object(content));
		config.file_save().map_err(|err| ModuleErrors::ConfigError(err))?;

		return Ok(());
	}

	#[cfg(feature = "ssr")]
	pub fn retrieve(&mut self, config: &Hconfig::HConfig::HConfig) -> Result<(), ModuleErrors>
	{
		use Hconfig::tinyjson::JsonValue;

		if (!self.id.isValid())
		{
			return Err(ModuleErrors::InvalidId);
		}
		let Some(JsonValue::Object(ref content)) = config.value_get(&self.getModulePath()) else {return Err(ModuleErrors::Empty)};

		self.timestamp = Self::timestamp_getFromValue(content.get("timestamp"));
		if let Some(JsonValue::String(content) ) = content.get("content"){
			self.content = content.clone();
		}
		if let Some(JsonValue::String(content) ) = content.get("type"){
			self.typeModule = content.clone();
		}
		self.pos = [0,0];
		if let Some(JsonValue::Number(content) ) = content.get("posX"){
			self.pos[0] = *content as i32;
		}
		if let Some(JsonValue::Number(content) ) = content.get("posY"){
			self.pos[1] = *content as i32;
		}
		self.size = [0,0];
		if let Some(JsonValue::Number(content) ) = content.get("sizeX"){
			self.size[0] = *content as u32;
		}
		if let Some(JsonValue::Number(content) ) = content.get("sizeY"){
			self.size[1] = *content as u32;
		}
		if let Some(JsonValue::Number(content) ) = content.get("depth"){
			self.depth = *content as u32;
		}

		return Ok(());
	}

	#[cfg(feature = "ssr")]
	pub fn remove(config: &mut Hconfig::HConfig::HConfig, name: ModuleID) -> bool
	{
		use Hconfig::tinyjson::JsonValue;
		if (!name.isValid())
		{
			return false;
		}
		let modulePath = Self::getModulePathNamed(&name.id);
		let Some(JsonValue::Object(_)) = config.value_get(&modulePath) else {return false};

		if config.value_remove(&modulePath) {
			return config.file_save().is_ok();
		}
		return false;
	}

	#[cfg(feature = "ssr")]
	pub fn retrieveMissingModule(config: &Hconfig::HConfig::HConfig, modules: Vec<ModuleID>) -> Vec<ModuleID>
	{
		use Hconfig::tinyjson::JsonValue;

		let Some(JsonValue::Object(ref arrayOfcontent)) = config.value_get("modules") else {return vec![]};

		let mut returning = vec![];
		arrayOfcontent.keys().cloned().for_each( |name|
		{
			if (!modules.iter().any(|module| module.id==name)) {
				returning.push(ModuleID{id:name.clone()});
			}
		});

		return returning;
	}

	#[cfg(feature = "ssr")]
	pub(crate) fn retrieveAll(config: &Hconfig::HConfig::HConfig) -> Result<Vec<Self>, ModuleErrors>
	{
		use Hconfig::tinyjson::JsonValue;

		let Some(JsonValue::Object(modules)) = config.value_get("modules") else {return Ok(Vec::new())};
		let mut moduleIds = modules.keys().cloned().collect::<Vec<_>>();
		moduleIds.sort();
		let mut contents = Vec::with_capacity(moduleIds.len());
		for moduleId in moduleIds
		{
			let mut content = Self::newFromName(&ModuleID {id: moduleId});
			content.retrieve(config)?;
			contents.push(content);
		}
		return Ok(contents);
	}

	#[cfg(feature = "ssr")]
	pub(crate) fn encryptedContent_set(config: &mut Hconfig::HConfig::HConfig, id: &ModuleID, content: String) -> Result<(), ModuleErrors>
	{
		use Hconfig::tinyjson::JsonValue;

		if (!id.isValid())
		{
			return Err(ModuleErrors::InvalidId);
		}
		let modulePath = Self::getModulePathNamed(&id.id);
		let Some(JsonValue::Object(_)) = config.value_get(&modulePath) else {return Err(ModuleErrors::Empty)};
		config.value_set(&format!("{}/content",modulePath),JsonValue::String(content));
		return Ok(());
	}

	#[cfg(feature = "ssr")]
	fn getModulePath(&self) -> String
	{
		return Self::getModulePathNamed(&self.id.id);
	}

	#[cfg(feature = "ssr")]
	fn getModulePathNamed(name: &String) -> String
	{
		return format!("modules/{}", name);
	}

	#[cfg(feature = "ssr")]
	fn timestamp_getFromValue(timestamp: Option<&Hconfig::tinyjson::JsonValue>) -> i64
	{
		use Hconfig::tinyjson::JsonValue;

		return match timestamp
		{
			Some(JsonValue::String(timestamp)) => timestamp.parse::<i64>().unwrap_or(0),
			Some(JsonValue::Number(timestamp)) => *timestamp as i64,
			_ => 0,
		};
	}

}

#[cfg(all(test, feature = "ssr"))]
mod tests
{
	use Hconfig::tinyjson::JsonValue;

	use super::{ModuleContent,ModuleErrors,ModuleID};

	#[test]
	fn moduleId_isOneBoundedPathSegment()
	{
		for id in ["AI_CONFIG","0d9c1c52-6a4b-4b52-8f5e-2f7f0f3f8d11"]
		{
			assert!(ModuleID {id: id.to_string()}.isValid());
		}
		for id in ["".to_string(),"a/b".to_string(),"a/".repeat(30_000),"a\nb".to_string(),"a".repeat(513)]
		{
			assert!(!ModuleID {id}.isValid());
		}
	}

	#[test]
	fn accountQuota_rejectsGrowthButKeepsExistingModulesEditable()
	{
		let directory = std::env::temp_dir().join(format!("webhome-quota-{}",uuid::Uuid::new_v4()));
		std::fs::create_dir_all(&directory).unwrap();
		let mut config = Hconfig::HConfig::HConfig::new::<Hconfig::IO::json::WrapperJson>(
			"quota".to_string(),directory.to_string_lossy().to_string(),
		).unwrap();
		let content_get = |id: usize,size: usize| ModuleContent {
			id: ModuleID {id: id.to_string()},
			content: "a".repeat(size),
			..Default::default()
		};
		let full = (0..ModuleContent::ACCOUNT_MODULE_MAXIMUM).map(|id| content_get(id,1)).collect::<Vec<_>>();
		assert!(ModuleContent::batch_validate(&config,&full).is_ok());
		let modules = full.iter()
			.map(|content| (content.id.id.clone(),JsonValue::Object(
				[("content".to_string(),JsonValue::String(content.content.clone()))].into(),
			)))
			.collect();
		config.value_set("modules",JsonValue::Object(modules));

		assert!(ModuleContent::batch_validate(&config,&[content_get(3,50)]).is_ok());
		assert!(matches!(
			ModuleContent::batch_validate(&config,&[content_get(ModuleContent::ACCOUNT_MODULE_MAXIMUM,1)]),
			Err(ModuleErrors::QuotaReached),
		));
		assert!(matches!(
			ModuleContent::batch_validate(&config,&[content_get(3,ModuleContent::ACCOUNT_CONTENT_MAXIMUM_BYTES)]),
			Err(ModuleErrors::QuotaReached),
		));
		std::fs::remove_dir_all(directory).unwrap();
	}

	#[test]
	fn timestampRead_acceptsStringAndNumber()
	{
		assert_eq!(
			ModuleContent::timestamp_getFromValue(Some(&JsonValue::String("42".to_string()))),
			42,
		);
		assert_eq!(
			ModuleContent::timestamp_getFromValue(Some(&JsonValue::Number(42.0))),
			42,
		);
	}

	#[test]
	fn timestampRead_defaultsInvalidValuesToZero()
	{
		assert_eq!(
			ModuleContent::timestamp_getFromValue(Some(&JsonValue::String("invalid".to_string()))),
			0,
		);
		assert_eq!(ModuleContent::timestamp_getFromValue(None), 0);
	}
}
