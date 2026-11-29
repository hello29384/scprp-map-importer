//! The allow-lists shared by both readers.
//!
//! Only geometry-relevant classes have their (non-Name) properties decoded, and
//! only these property names are kept. Everything else is skipped, so scripts
//! and unrelated instances are never interpreted. These sets started as the
//! Python reader's `GEOMETRY_CLASSES` and `PROPERTIES`; the light classes
//! (`Attachment`, `*Light`), the SurfaceGui classes, `Lighting` and their
//! properties were added on top.

/// Classes whose properties we decode. Others still become bare nodes so the
/// parent/child tree stays intact (needed for path building and root
/// selection). `Name` is decoded for every class regardless.
pub const GEOMETRY_CLASSES: &[&str] = &[
    "Part",
    "MeshPart",
    "UnionOperation",
    "IntersectOperation",
    "NegateOperation",
    "TrussPart",
    "WedgePart",
    "CornerWedgePart",
    "Seat",
    "VehicleSeat",
    "SpawnLocation",
    "Terrain",
    "Model",
    "Folder",
    "SpecialMesh",
    "BlockMesh",
    "CylinderMesh",
    "FileMesh",
    "Decal",
    "Texture",
    "SurfaceAppearance",
    "MaterialVariant",
    // Which custom materials replace materials (see `convert::material_overrides`)
    "MaterialService",
    "Attachment",
    "PointLight",
    "SpotLight",
    "SurfaceLight",
    "SurfaceGui",
    "PartOperationAsset",
    "Frame",
    "CanvasGroup",
    "TextLabel",
    "TextButton",
    "ImageLabel",
    "ImageButton",
    "UICorner",
    // What the map's own lighting was like (see `lights::SourceLighting`)
    "Lighting",
];

/// Properties kept when present on a geometry class. "Name" is kept on every
/// class so instance paths resolve.
pub const PROPERTIES: &[&str] = &[
    "Name",
    "CFrame",
    "Size",
    "size",
    "Color",
    "Color3uint8",
    "BrickColor",
    "Material",
    "MaterialVariant",
    "MaterialVariantSerialized",
    "Transparency",
    "Reflectance",
    "CanCollide",
    "CanTouch",
    "CanQuery",
    "CastShadow",
    "Anchored",
    "Shape",
    "shape",
    "MeshId",
    "MeshID",
    "MeshContent",
    "TextureId",
    "TextureID",
    "TextureContent",
    "MeshSize",
    "InitialSize",
    "Scale",
    "Offset",
    "VertexColor",
    "MeshType",
    "DoubleSided",
    "Texture",
    "Color3",
    "Face",
    "StudsPerTileU",
    "StudsPerTileV",
    "OffsetStudsU",
    "OffsetStudsV",
    "ColorMap",
    "ColorMapContent",
    "StudsPerTile",
    "BaseMaterial",
    "NormalMap",
    "NormalMapContent",
    "RoughnessMap",
    "RoughnessMapContent",
    "MetalnessMap",
    "MetalnessMapContent",
    "AlphaMode",
    "UsePartColor",
    "AssetId",
    "RenderFidelity",
    "CollisionFidelity",
    "PrimaryPart",
    "WorldPivotData",
    "TopSurface",
    "BottomSurface",
    "LeftSurface",
    "RightSurface",
    "FrontSurface",
    "BackSurface",
    "Brightness",
    "Range",
    "Shadows",
    "Enabled",
    "Angle",
    // SurfaceGui
    "SizingMode",
    "CanvasSize",
    "PixelsPerStud",
    "LightInfluence",
    "AlwaysOnTop",
    "ZOffset",
    "ClipsDescendants",
    // GuiObject (Size is shared with parts; here it's a UDim2)
    "Position",
    "AnchorPoint",
    "Rotation",
    "BackgroundColor3",
    "BackgroundTransparency",
    "BorderColor3",
    "BorderSizePixel",
    "Visible",
    "ZIndex",
    "GroupTransparency",
    "CornerRadius",
    // Text
    "Text",
    "TextColor3",
    "TextSize",
    "TextScaled",
    "TextWrapped",
    "TextXAlignment",
    "TextYAlignment",
    "FontFace",
    "TextTransparency",
    "TextStrokeColor3",
    "TextStrokeTransparency",
    "RichText",
    "LineHeight",
    // Image (`ImageContent` in newer XML files)
    "Image",
    "ImageContent",
    "ImageColor3",
    "ImageTransparency",
    "ScaleType",
    "ImageRectOffset",
    "ImageRectSize",
    // Union assets downloaded from Roblox (see `unions.rs`)
    "ChildData",
    "ChildData2",
    // Their finished shape (see `csg.rs`)
    "MeshData",
    // What meshes collide as, and its volume (see `physics.rs`)
    "PhysicalConfigData",
    "UnscaledVolume",
    // Terrain voxels and material colours (see `terrain.rs`)
    "SmoothGrid",
    "MaterialColors",
    // Lighting (`Brightness` is shared with the lights)
    "Ambient",
    "OutdoorAmbient",
    "ExposureCompensation",
];

pub fn is_geometry_class(name: &str) -> bool {
    GEOMETRY_CLASSES.contains(&name)
}

/// `name` as it appears in [`PROPERTIES`], if it's wanted.
pub fn wanted_property(name: &str) -> Option<&'static str> {
    static SET: std::sync::OnceLock<std::collections::HashSet<&'static str>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        let mut set: std::collections::HashSet<&'static str> = PROPERTIES.iter().copied().collect();
        // MaterialService's `<Material>Name`, for every material: the custom
        // material it's drawn with (see `convert::material_overrides`).
        for (_, material) in crate::enums::enum_members("Material") {
            set.insert(Box::leak(format!("{material}Name").into_boxed_str()));
        }
        set
    })
    .get(name)
    .copied()
}
