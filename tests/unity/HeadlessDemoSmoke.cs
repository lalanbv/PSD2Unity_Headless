using System;
using System.Collections.Generic;
using System.IO;
using Psd2UnityPro;
using SimpleJSON;
using TMPro;
using UnityEditor;
using UnityEngine;
using ZHEngine.UI;

public static class HeadlessDemoSmoke
{
    private const string Assets = "Assets/HeadlessFixture/Demo.psd-assets";
    private const string Json = "Assets/HeadlessFixture/Demo.psd-structure.json";
    private const string TestFont = "Assets/HeadlessFixture/TestFont.asset";
    private const string Receipt = "headless-import-smoke.json";
    private const string ButtonPath = Assets + "/RtDemoPanel/RtConfirmAction/BtnConfirm";

    [Serializable]
    private sealed class Evidence
    {
        public string unity;
        public bool exactImporterFiles, defaultButtonSpritesMissing, preparedButtonSprites, geometry, ordering, editableTextMetadata;
        public int textNodes, imageNodes, buttonNodes;
    }

    public static void Run()
    {
        Require(Application.isBatchMode && Path.GetFileName(Path.GetDirectoryName(Application.dataPath)) == "unity-headless-isolation",
            "Not an isolated project");
        Require(File.ReadAllText("headless-smoke.marker").Trim() == "psd2ui-headless-smoke-v1" && !File.Exists(Receipt), "Not a fresh fixture");
        var evidence = new Evidence { unity = Application.unityVersion, exactImporterFiles = true };
        Directory.CreateDirectory(UIResProcessor.c_ArtUIPath);
        Directory.CreateDirectory(UIResProcessor.c_ResourcesUIPath);
        var sourceFont = AssetDatabase.LoadAssetAtPath<Font>("Assets/HeadlessFixture/FixtureFont.ttf");
        Require(sourceFont != null, "Missing isolated font fixture");
        var font = TMP_FontAsset.CreateFontAsset(sourceFont);
        Require(font != null, "Fixture font was not created");
        AssetDatabase.CreateAsset(font, TestFont);
        AssetDatabase.AddObjectToAsset(font.material, font);
        foreach (Texture2D atlas in font.atlasTextures) AssetDatabase.AddObjectToAsset(atlas, font);
        AssetDatabase.SaveAssets();
        var fonts = new Dictionary<string, string> { { "MicrosoftYaHei", TestFont }, { "ArialMT", TestFont }, { "default_SDF", TestFont } };

        SetType("normal", TextureImporterType.Default);
        SetType("pressed", TextureImporterType.Default);
        var first = Compose(fonts);
        try
        {
            var button = first.GetComponentInChildren<UButton>();
            Require(button != null, "Button node missing on default import");
            evidence.defaultButtonSpritesMissing = button.spriteState.pressedSprite == null && button.GetComponent<UImage>().sprite == null;
        }
        finally { UnityEngine.Object.DestroyImmediate(first); }

        SetType("normal", TextureImporterType.Sprite);
        SetType("pressed", TextureImporterType.Sprite);
        var root = Compose(fonts);
        try
        {
            var panel = root.transform.Find("RtDemoPanel");
            Require(panel != null && root.transform.childCount == 1 && panel.childCount == 3, "Wrong hierarchy");
            Require(panel.GetChild(0).name == "ImgDemoPanel" && panel.GetChild(1).name == "text" && panel.GetChild(2).name == "RtConfirmAction", "Wrong draw order");
            evidence.ordering = true;
            var previewImage = panel.GetChild(0).GetComponent<UImage>();
            Require(previewImage != null && AssetDatabase.GetAssetPath(previewImage.sprite) == Assets + "/RtDemoPanel/DemoPanel.png", "Wrong image or resource path");
            AssertGeometry(previewImage.rectTransform, 650, 365, 621, 315);
            var button = panel.Find("RtConfirmAction/BtnConfirm").GetComponent<UButton>();
            Require(button != null && AssetDatabase.GetAssetPath(button.GetComponent<UImage>().sprite) == ButtonPath + "--normal.png" &&
                AssetDatabase.GetAssetPath(button.spriteState.pressedSprite) == ButtonPath + "--pressed.png", "Wrong button sprites");
            AssertGeometry(button.GetComponent<RectTransform>(), 694, 540, 143, 49);
            evidence.preparedButtonSprites = true;
            evidence.geometry = true;
            var label = panel.Find("text/TxtTitle").GetComponent<UText>();
            Require(label != null && label.text == "\u79bb\u7ebf\u751f\u6210\u793a\u4f8b" && label.fontSize == 32 && label.font == font &&
                ((Color32)label.color).Equals(new Color32(242, 244, 249, 255)), "Wrong imported text metadata");
            evidence.editableTextMetadata = true;
            evidence.imageNodes = root.GetComponentsInChildren<UImage>().Length;
            evidence.buttonNodes = root.GetComponentsInChildren<UButton>().Length;
            evidence.textNodes = root.GetComponentsInChildren<UText>().Length;
            Require(evidence.imageNodes == 2 && evidence.buttonNodes == 1 && evidence.textNodes == 3, "Wrong node counts");
            using (var stream = new FileStream(Receipt, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            using (var writer = new StreamWriter(stream)) writer.WriteLine(JsonUtility.ToJson(evidence, true));
        }
        finally { UnityEngine.Object.DestroyImmediate(root); }
    }

    private static GameObject Compose(Dictionary<string, string> fonts)
    {
        var root = new GameObject("HeadlessAcceptance", typeof(RectTransform));
        root.GetComponent<RectTransform>().sizeDelta = new Vector2(1920, 1080);
        try
        {
            new UGUIProcessor(new Setting()).Process(new PsdNode(Assets, fonts, JSON.Parse(File.ReadAllText(Json))), root);
            return root;
        }
        catch
        {
            UnityEngine.Object.DestroyImmediate(root);
            throw;
        }
    }

    private static void AssertGeometry(RectTransform transform, int left, int top, int width, int height)
    {
        var corners = new Vector3[4];
        transform.GetWorldCorners(corners);
        Require((corners[1] - new Vector3(left - 960, 540 - top, 0)).sqrMagnitude < 0.001f &&
            (corners[3] - new Vector3(left + width - 960, 540 - top - height, 0)).sqrMagnitude < 0.001f,
            "Wrong world geometry: " + transform.name);
    }

    private static void SetType(string state, TextureImporterType type)
    {
        var importer = AssetImporter.GetAtPath(ButtonPath + "--" + state + ".png") as TextureImporter;
        Require(importer != null, "Missing button fixture: " + state);
        importer.textureType = type;
        if (type == TextureImporterType.Sprite) importer.spriteImportMode = SpriteImportMode.Single;
        importer.SaveAndReimport();
    }

    private static void Require(bool success, string message)
    {
        if (!success) throw new InvalidOperationException(message);
    }
}
