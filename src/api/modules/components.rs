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
	InvalidBatch,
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
	#[cfg(feature = "ssr")]
	const TYPE_MAXIMUM_BYTES: usize = 64;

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

	#[cfg(feature = "ssr")]
	fn modules_get(config: &Hconfig::HConfig::HConfig) -> Option<&std::collections::HashMap<String,Hconfig::tinyjson::JsonValue>>
	{
		use Hconfig::tinyjson::JsonValue;

		let JsonValue::Object(root) = config.root_get() else {return None};
		let Some(JsonValue::Object(modules)) = root.get("modules") else {return None};
		return Some(modules);
	}

	/// Saves the modules in one write, or none of them when the batch is refused. Without
	/// `overwrite`, the modules at least as recent on the server are kept and returned.
	#[cfg(feature = "ssr")]
	pub(crate) fn batch_update(config: &mut Hconfig::HConfig::HConfig, contents: Vec<Self>, overwrite: bool) -> Result<Vec<Self>, ModuleErrors>
	{
		use Htrace::HTrace;

		Self::batch_validate(config,&contents)?;
		let (accepted,outdated): (Vec<_>,Vec<_>) = contents.into_iter()
			.partition(|content| overwrite || content.timestamp > content.storedTimestamp_get(config));
		Self::quota_require(config,&accepted)?;

		let outdated = outdated.into_iter()
			.map(|mut content| {
				match content.retrieve(config)
				{
					Ok(()) => {},
					// Only a new module without any valid timestamp.
					Err(ModuleErrors::Empty) => content.timestamp = 0,
					Err(error) => return Err(error),
				}
				return Ok(content);
			})
			.collect::<Result<Vec<_>,_>>()?;
		if (accepted.is_empty())
		{
			return Ok(outdated);
		}
		for content in accepted
		{
			HTrace!("self.timestamp update for {:?} : {}",content.id,content.timestamp);
			config.value_set(&content.getModulePath(),content.storedValue_get());
		}
		config.file_save().map_err(ModuleErrors::ConfigError)?;
		return Ok(outdated);
	}

	#[cfg(feature = "ssr")]
	fn batch_validate(config: &Hconfig::HConfig::HConfig, contents: &[Self]) -> Result<(), ModuleErrors>
	{
		use std::collections::HashSet;

		// An account already above the limit still sends all its modules at once. Beyond that, a
		// batch without duplicates always adds a module.
		let storedCount = Self::modules_get(config).map_or(0,|modules| modules.len());
		if (contents.len() > Self::ACCOUNT_MODULE_MAXIMUM.max(storedCount))
		{
			return Err(ModuleErrors::QuotaReached);
		}
		let mut ids = HashSet::with_capacity(contents.len());
		for content in contents
		{
			if (!content.id.isValid())
			{
				return Err(ModuleErrors::InvalidId);
			}
			if (content.typeModule.len() > Self::TYPE_MAXIMUM_BYTES || !ids.insert(&content.id))
			{
				return Err(ModuleErrors::InvalidBatch);
			}
		}
		return Ok(());
	}

	/// `contents` must be exactly what will be written, without any duplicate.
	/// An account already above a limit can still update its modules as long as it does not grow.
	#[cfg(feature = "ssr")]
	fn quota_require(config: &Hconfig::HConfig::HConfig, contents: &[Self]) -> Result<(), ModuleErrors>
	{
		let modules = Self::modules_get(config);
		let countBefore = modules.map_or(0,|modules| modules.len());
		let bytesBefore = modules.map_or(0,|modules| modules.values().map(Self::storedBytes_get).sum::<usize>());
		let mut count = countBefore;
		let mut bytes = bytesBefore;
		for content in contents
		{
			match modules.and_then(|modules| modules.get(&content.id.id))
			{
				Some(stored) => bytes -= Self::storedBytes_get(stored),
				None => count += 1,
			}
			bytes += content.content.len() + content.typeModule.len();
		}
		if ((count > Self::ACCOUNT_MODULE_MAXIMUM && count > countBefore)
			|| (bytes > Self::ACCOUNT_CONTENT_MAXIMUM_BYTES && bytes > bytesBefore))
		{
			return Err(ModuleErrors::QuotaReached);
		}
		return Ok(());
	}

	#[cfg(feature = "ssr")]
	fn storedBytes_get(module: &Hconfig::tinyjson::JsonValue) -> usize
	{
		use Hconfig::tinyjson::JsonValue;

		let JsonValue::Object(module) = module else {return 0};
		return ["content","type"].iter()
			.map(|field| match module.get(*field)
			{
				Some(JsonValue::String(value)) => value.len(),
				_ => 0,
			})
			.sum();
	}

	#[cfg(feature = "ssr")]
	fn storedTimestamp_get(&self, config: &Hconfig::HConfig::HConfig) -> i64
	{
		use Hconfig::tinyjson::JsonValue;

		return match Self::modules_get(config).and_then(|modules| modules.get(&self.id.id))
		{
			Some(JsonValue::Object(module)) => Self::timestamp_getFromValue(module.get("timestamp")),
			_ => 0,
		};
	}

	#[cfg(feature = "ssr")]
	fn storedValue_get(self) -> Hconfig::tinyjson::JsonValue
	{
		use std::collections::HashMap;
		use Hconfig::tinyjson::JsonValue;

		let mut content = HashMap::new();
		content.insert("timestamp".to_string(), JsonValue::String(self.timestamp.to_string()));
		content.insert("content".to_string(), JsonValue::String(self.content));
		content.insert("type".to_string(), JsonValue::String(self.typeModule));
		content.insert("posX".to_string(), JsonValue::Number(self.pos[0] as f64));
		content.insert("posY".to_string(), JsonValue::Number(self.pos[1] as f64));
		content.insert("sizeX".to_string(), JsonValue::Number(self.size[0] as f64));
		content.insert("sizeY".to_string(), JsonValue::Number(self.size[1] as f64));
		content.insert("depth".to_string(), JsonValue::Number(self.depth as f64));
		return JsonValue::Object(content);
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
		let Some(arrayOfcontent) = Self::modules_get(config) else {return vec![]};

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
		let Some(modules) = Self::modules_get(config) else {return Ok(Vec::new())};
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

	struct AccountFixture
	{
		directory: std::path::PathBuf,
	}

	impl AccountFixture
	{
		fn new() -> Self
		{
			Htrace::htracer::HTracer::globalContext_set(Htrace::components::context::Context::default());
			let directory = std::env::temp_dir().join(format!("webhome-quota-{}",uuid::Uuid::new_v4()));
			std::fs::create_dir_all(&directory).unwrap();
			return Self {directory};
		}

		/// Reads the file again, as each request does.
		fn config_get(&self) -> Hconfig::HConfig::HConfig
		{
			return Hconfig::HConfig::HConfig::new::<Hconfig::IO::json::WrapperJson>(
				"account".to_string(),self.directory.to_string_lossy().to_string(),
			).unwrap();
		}

		fn file_get(&self) -> String
		{
			return std::fs::read_to_string(self.directory.join("account.json")).unwrap_or_default();
		}

		fn update(&self, contents: Vec<ModuleContent>, overwrite: bool) -> Result<Vec<ModuleContent>,ModuleErrors>
		{
			return ModuleContent::batch_update(&mut self.config_get(),contents,overwrite);
		}
	}

	impl Drop for AccountFixture
	{
		fn drop(&mut self)
		{
			let _ = std::fs::remove_dir_all(&self.directory);
		}
	}

	fn content_get(id: usize, timestamp: i64, size: usize) -> ModuleContent
	{
		return ModuleContent {
			id: ModuleID {id: id.to_string()},
			timestamp,
			content: "a".repeat(size),
			..Default::default()
		};
	}

	#[test]
	fn accountQuota_rejectsGrowthButKeepsExistingModulesEditable()
	{
		let account = AccountFixture::new();
		let maximum = ModuleContent::ACCOUNT_MODULE_MAXIMUM;
		assert!(account.update((0..maximum).map(|id| content_get(id,1,1)).collect(),false).unwrap().is_empty());
		let before = account.file_get();

		for refused in [
			vec![content_get(3,2,2),content_get(maximum,2,1)],
			vec![content_get(4,2,2),content_get(3,2,ModuleContent::ACCOUNT_CONTENT_MAXIMUM_BYTES)],
		]
		{
			assert!(matches!(account.update(refused,false),Err(ModuleErrors::QuotaReached)));
			assert_eq!(account.file_get(),before);
		}
		assert!(account.update(vec![content_get(3,2,50)],false).unwrap().is_empty());
	}

	#[test]
	fn accountQuota_keepsAccountsAboveTheLimitsEditableWithoutGrowth()
	{
		let account = AccountFixture::new();
		let mut config = account.config_get();
		let oversized = ModuleContent::ACCOUNT_CONTENT_MAXIMUM_BYTES + 10;
		for id in 0..=ModuleContent::ACCOUNT_MODULE_MAXIMUM
		{
			let content = content_get(id,1,if (id == 0) {oversized} else {0});
			config.value_set(&content.getModulePath(),content.storedValue_get());
		}

		assert!(ModuleContent::quota_require(&config,&[content_get(0,2,oversized)]).is_ok());
		assert!(ModuleContent::quota_require(&config,&[content_get(0,2,oversized - 5),content_get(1,2,5)]).is_ok());
		let typed = ModuleContent {typeModule: "T".to_string(),..content_get(0,2,oversized)};
		for refused in [content_get(0,2,oversized + 1),content_get(1,2,1),content_get(1_000,2,0),typed]
		{
			assert!(matches!(ModuleContent::quota_require(&config,&[refused]),Err(ModuleErrors::QuotaReached)));
		}
	}

	#[test]
	fn accountQuota_ignoresTheSpaceOfRejectedEntries()
	{
		let account = AccountFixture::new();
		let half = ModuleContent::ACCOUNT_CONTENT_MAXIMUM_BYTES / 2;
		account.update(vec![content_get(0,10,half),content_get(1,10,half)],false).unwrap();

		// The first entry is too old to replace the stored one: it does not free anything.
		assert!(matches!(
			account.update(vec![content_get(0,5,0),content_get(2,10,half)],false),
			Err(ModuleErrors::QuotaReached),
		));
		assert!(account.config_get().value_get("modules/2").is_none());
		// Nor does a rejected entry count against the limit.
		let outdated = account.update(vec![content_get(0,5,half * 2),content_get(1,11,1)],false).unwrap();
		assert_eq!(outdated.len(),1);
		assert_eq!((outdated[0].timestamp,outdated[0].content.len()),(10,half));
	}

	#[test]
	fn batchUpdate_refusesInvalidBatchesBeforeAnyWrite()
	{
		let account = AccountFixture::new();
		account.update(vec![content_get(0,1,1)],false).unwrap();
		let before = account.file_get();
		let typed_get = |size: usize| ModuleContent {typeModule: "t".repeat(size),..content_get(2,2,1)};
		for refused in [
			vec![content_get(0,2,2),content_get(1,2,1),content_get(0,3,3)],
			vec![content_get(0,2,2),typed_get(ModuleContent::TYPE_MAXIMUM_BYTES + 1)],
		]
		{
			for overwrite in [false,true]
			{
				assert!(matches!(account.update(refused.clone(),overwrite),Err(ModuleErrors::InvalidBatch)));
				assert_eq!(account.file_get(),before);
			}
		}
		let tooMany = (0..=ModuleContent::ACCOUNT_MODULE_MAXIMUM).map(|id| content_get(id,2,1)).collect();
		assert!(matches!(account.update(tooMany,false),Err(ModuleErrors::QuotaReached)));
		assert_eq!(account.file_get(),before);
		assert!(account.update(vec![typed_get(ModuleContent::TYPE_MAXIMUM_BYTES)],false).is_ok());
	}

	#[test]
	fn batchUpdate_savesEveryModuleOfAnAccountAboveTheLimit()
	{
		let account = AccountFixture::new();
		let count = ModuleContent::ACCOUNT_MODULE_MAXIMUM + 44;
		let mut config = account.config_get();
		for id in 0..count
		{
			let content = content_get(id,1,1);
			config.value_set(&content.getModulePath(),content.storedValue_get());
		}
		config.file_save().unwrap();
		let batch_get = |ids: std::ops::Range<usize>| ids.map(|id| content_get(id,2,3)).collect::<Vec<_>>();

		let before = account.file_get();
		let mut duplicated = batch_get(0..count - 1);
		duplicated.push(content_get(0,3,3));
		assert!(matches!(account.update(duplicated,false),Err(ModuleErrors::InvalidBatch)));
		// One more module, either with all the others, instead of one of them, or alone.
		for ids in [0..count + 1,1..count + 1,count..count + 1]
		{
			assert!(matches!(account.update(batch_get(ids),false),Err(ModuleErrors::QuotaReached)));
		}
		assert_eq!(account.file_get(),before);

		assert!(account.update(batch_get(0..count),false).unwrap().is_empty());
		let stored = ModuleContent::retrieveAll(&account.config_get()).unwrap();
		assert_eq!(stored.len(),count);
		assert!(stored.iter().all(|content| content.timestamp == 2 && content.content.len() == 3));
	}

	#[test]
	fn batchUpdate_keepsNewerModulesUnlessOverwriting()
	{
		let account = AccountFixture::new();
		account.update(vec![content_get(0,10,3)],false).unwrap();
		let before = account.file_get();

		let outdated = account.update(vec![content_get(0,10,5)],false).unwrap();
		assert_eq!((outdated[0].timestamp,outdated[0].content.len()),(10,3));
		assert_eq!(account.file_get(),before);
		// A new module without a valid timestamp is not created, even empty.
		assert_eq!(account.update(vec![content_get(1,0,5),content_get(2,1,5)],false).unwrap()[0].timestamp,0);
		assert!(account.config_get().value_get("modules/1").is_none());
		assert!(account.config_get().value_get("modules/2").is_some());

		assert!(account.update(vec![content_get(0,1,5)],true).unwrap().is_empty());
		let mut stored = ModuleContent::newFromName(&ModuleID {id: "0".to_string()});
		stored.retrieve(&account.config_get()).unwrap();
		assert_eq!((stored.timestamp,stored.content.len()),(1,5));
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
