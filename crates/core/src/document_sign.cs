using System;
using System.Collections.Generic;
using System.IO;
using System.IO.Packaging;
using System.Linq;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Security.Cryptography.Xml;
using System.Xml;

// Windows owns the key operation, including any smart-card PIN prompt. Only
// the certificate public key and the document signature leave the provider.
public static class CellanDocumentSignature {
    const string Dsig = SignedXml.XmlDsigNamespaceUrl;
    const string Sha256 = "http://www.w3.org/2001/04/xmlenc#sha256";
    const string RsaSha256 = "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256";
    const string Office = "http://schemas.microsoft.com/office/2006/digsig";
    const string Opc = "http://schemas.openxmlformats.org/package/2006/digital-signature";
    const string Origin = "http://schemas.openxmlformats.org/package/2006/relationships/digital-signature/origin";

    static void Require(bool ok, string message) {
        if (!ok) throw new InvalidDataException(message);
    }
    static bool SameCert(X509Certificate cert, string thumbprint) {
        return cert != null && String.Equals(cert.GetCertHashString(), thumbprint, StringComparison.OrdinalIgnoreCase);
    }

    public static void SignPackage(string path, X509Certificate2 certificate) {
        using (var p = Package.Open(path, FileMode.Open, FileAccess.ReadWrite)) {
            var manager = new PackageDigitalSignatureManager(p);
            Require(!manager.IsSigned, "Old document signatures are still present.");
            var originUri = new Uri("/_xmlsignatures/origin.sigs", UriKind.Relative);
            Require(!p.PartExists(originUri), "Signature origin part is already in use.");
            var parts = new List<Uri>();
            var selectors = new List<PackageRelationshipSelector>();
            Action<PackageRelationship> include = r => selectors.Add(
                new PackageRelationshipSelector(r.SourceUri, PackageRelationshipSelectorType.Id, r.Id));
            foreach (var r in p.GetRelationships()) include(r);
            foreach (var part in p.GetParts()) {
                if (PackUriHelper.IsRelationshipPartUri(part.Uri)) continue;
                parts.Add(part.Uri);
                foreach (var r in part.GetRelationships()) include(r);
            }
            var originPart = p.CreatePart(originUri, "application/vnd.openxmlformats-package.digital-signature-origin");
            p.CreateRelationship(originUri, TargetMode.Internal, Origin);
            manager = new PackageDigitalSignatureManager(p);
            manager.CertificateOption = CertificateEmbeddingOption.InSignaturePart;
            manager.HashAlgorithm = Sha256;
            var created = manager.Sign(parts, certificate, selectors, "idPackageSignature");
            // WindowsBase writes the XML signature under a generated service URI.
            // Use the conventional Office part names while keeping its signed XML unchanged.
            var oldPart = created.SignaturePart;
            var xmlUri = new Uri("/_xmlsignatures/sig1.xml", UriKind.Relative);
            if(oldPart.Uri != xmlUri) {
                var rel = originPart.GetRelationshipsByType(Origin.Replace("/origin","/signature")).Single();
                Require(!oldPart.GetRelationships().Any(), "Unexpected references on generated signature part.");
                var part=p.CreatePart(xmlUri, oldPart.ContentType, CompressionOption.Normal);
                using(var input=oldPart.GetStream()) using(var output=part.GetStream(FileMode.Create)) input.CopyTo(output);
                originPart.DeleteRelationship(rel.Id);
                originPart.CreateRelationship(PackUriHelper.GetRelativeUri(originUri, xmlUri), TargetMode.Internal, rel.RelationshipType,rel.Id);
                p.DeletePart(oldPart.Uri);
            }
        }
    }

    public static void VerifyPackage(string path, string thumbprint) {
        using (var p = Package.Open(path, FileMode.Open, FileAccess.Read)) {
            var m = new PackageDigitalSignatureManager(p);
            Require(m.IsSigned && m.Signatures.Count > 0 &&
                m.VerifySignatures(true) == VerifyResult.Success, "The original package signature is invalid or cannot be verified.");
            foreach (var s in m.Signatures) {
                var signedParts = new HashSet<Uri>(s.SignedParts);
                var workbook = p.GetRelationships().Single(r => r.RelationshipType.EndsWith("/officeDocument", StringComparison.Ordinal));
                var main = PackUriHelper.ResolvePartUri(workbook.SourceUri, workbook.TargetUri);
                Require(signedParts.Contains(main), "Signature does not cover the workbook.");
                foreach (var r in p.GetPart(main).GetRelationships().Where(r=>r.RelationshipType.EndsWith("/worksheet", StringComparison.Ordinal)))
                    Require(signedParts.Contains(PackUriHelper.ResolvePartUri(r.SourceUri,r.TargetUri)), "Signature does not cover a worksheet.");
                Action<PackageRelationship> coveredRelationship = r => {
                    if (r.RelationshipType.StartsWith(Origin.Substring(0,Origin.LastIndexOf('/')+1),StringComparison.Ordinal)) return;
                    if (String.IsNullOrEmpty(thumbprint) &&
                       (r.RelationshipType.EndsWith("/metadata/core-properties",StringComparison.Ordinal) ||
                        r.RelationshipType.EndsWith("/extended-properties",StringComparison.Ordinal))) return;
                    Require(s.SignedRelationshipSelectors.Any(selector => selector.SourceUri==r.SourceUri &&
                        selector.SelectionCriteria==(selector.SelectorType==PackageRelationshipSelectorType.Id?r.Id:r.RelationshipType)),
                        "Uncovered workbook relationship: "+r.Id);
                };
                foreach(var r in p.GetRelationships()) coveredRelationship(r);
                foreach(var part in p.GetParts()) {
                    if(PackUriHelper.IsRelationshipPartUri(part.Uri) || part.ContentType.StartsWith("application/vnd.openxmlformats-package.digital-signature-",StringComparison.Ordinal)) continue;
                    if(String.IsNullOrEmpty(thumbprint) && (part.ContentType=="application/vnd.openxmlformats-package.core-properties+xml" ||
                        part.ContentType=="application/vnd.openxmlformats-officedocument.extended-properties+xml")) continue;
                    Require(signedParts.Contains(part.Uri),"Uncovered workbook part: "+part.Uri);
                    foreach(var r in part.GetRelationships()) coveredRelationship(r);
                }
                if (!String.IsNullOrEmpty(thumbprint)) {
                    Require(m.Signatures.Count == 1 && SameCert(s.Signer, thumbprint), "Signed by another certificate.");
                }
            }
        }
    }

    public static void RemovePackageSignatures(string path) {
        using (var p = Package.Open(path, FileMode.Open, FileAccess.ReadWrite)) {
            var manager = new PackageDigitalSignatureManager(p);
            Require(manager.IsSigned, "The package has unrecognized document signature parts.");
            // The package API deletes parts reached through signature relationships.
            // Check the relationship graph first so a malformed target can never
            // make removal discard an unrelated workbook part.
            foreach (var r in p.GetRelationshipsByType(Origin)) {
                var origin = p.GetPart(PackUriHelper.ResolvePartUri(r.SourceUri,r.TargetUri));
                Require(origin.ContentType == "application/vnd.openxmlformats-package.digital-signature-origin", "Invalid signature origin target.");
                foreach (var sr in origin.GetRelationships()) {
                    Require(sr.RelationshipType == Origin.Replace("/origin","/signature"), "Unexpected signature relationship.");
                    var sig = p.GetPart(PackUriHelper.ResolvePartUri(sr.SourceUri,sr.TargetUri));
                    Require(sig.ContentType == "application/vnd.openxmlformats-package.digital-signature-xmlsignature+xml", "Invalid signature target.");
                    foreach (var cr in sig.GetRelationships()) {
                        Require(cr.RelationshipType == Origin.Replace("/origin","/certificate"), "Unexpected certificate relationship.");
                        var cert = p.GetPart(PackUriHelper.ResolvePartUri(cr.SourceUri,cr.TargetUri));
                        Require(cert.ContentType == "application/vnd.openxmlformats-package.digital-signature-certificate" && !cert.GetRelationships().Any(), "Invalid signature certificate part.");
                    }
                }
            }
            manager.RemoveAllSignatures();
        }
    }

    static XmlElement Element(XmlNode parent, string ns, string name, string text = null) {
        var owner = parent as XmlDocument ?? parent.OwnerDocument;
        var e = owner.CreateElement(name, ns);
        parent.AppendChild(e);
        if (text != null) e.InnerText = text;
        return e;
    }
    static XmlElement Property(XmlElement properties, string id) {
        var prop = Element(properties, Dsig, "SignatureProperty");
        prop.SetAttribute("Id", id);
        prop.SetAttribute("Target", "#idPackageSignature");
        return prop;
    }
    static void Attach(SignedXml signature, string id, XmlDocument children) {
        var obj = new DataObject();
        obj.Id = id;
        obj.Data = children.DocumentElement.ChildNodes;
        signature.AddObject(obj);
        var reference = new Reference("#"+id);
        reference.Type = Dsig + "Object";
        reference.DigestMethod = Sha256;
        signature.AddReference(reference);
    }

    static string StreamUri(string name) {
        // BIFF uses the OLE stream name verbatim, including spaces. In the
        // attribute value Office spells forbidden XML controls as a literal
        // numeric character reference (the XML writer then escapes the ampersand).
        var address = new System.Text.StringBuilder("/");
        foreach(char c in name) {
            if(c=='\t' || c=='\r' || c=='\n') address.Append(' ');
            else if(c < 32) address.Append("&#").Append(((int)c).ToString(System.Globalization.CultureInfo.InvariantCulture)).Append(";");
            else address.Append(c);
        }
        return address.Append("?ContentType=application/octet-stream").ToString();
    }
    static string FileDigest(string path, string algorithm) {
        HashAlgorithm hash;
        switch(algorithm) {
        case "http://www.w3.org/2000/09/xmldsig#sha1": hash=SHA1.Create();break;
        case Sha256: hash=SHA256.Create();break;
        case "http://www.w3.org/2001/04/xmldsig-more#sha384": hash=SHA384.Create();break;
        case "http://www.w3.org/2001/04/xmlenc#sha512": hash=SHA512.Create();break;
        default: throw new InvalidDataException("Unsupported stream digest.");
        }
        using(hash) using(var file=File.OpenRead(path)) return Convert.ToBase64String(hash.ComputeHash(file));
    }

    public static void SignCompound(string directory,string[] names,string signaturePath,X509Certificate2 cert) {
        var doc = new XmlDocument { PreserveWhitespace = true };
        var signature = new SignedXml(doc);
        signature.Signature.Id = "idPackageSignature";
        signature.SignedInfo.SignatureMethod = RsaSha256;
        signature.KeyInfo = new KeyInfo();
        signature.KeyInfo.AddClause(new KeyInfoX509Data(cert));
        var pkg = new XmlDocument();
        var root = Element(pkg,Dsig,"Wrapper");
        var manifest = Element(root,Dsig,"Manifest");
        for(int i=0;i<names.Length;i++) {
            var r = Element(manifest,Dsig,"Reference");
            r.SetAttribute("URI",StreamUri(names[i]));
            Element(r,Dsig,"DigestMethod").SetAttribute("Algorithm",Sha256);
            Element(r,Dsig,"DigestValue",FileDigest(Path.Combine(directory,i.ToString()),Sha256));
        }
        var time = Element(Property(Element(root,Dsig,"SignatureProperties"),"idSignatureTime"),Opc,"SignatureTime");
        Element(time,Opc,"Format","YYYY-MM-DDThh:mm:ssTZD");
        Element(time,Opc,"Value",DateTime.UtcNow.ToString("yyyy-MM-dd'T'HH:mm:ss'Z'",System.Globalization.CultureInfo.InvariantCulture));
        Attach(signature,"idPackageObject",pkg);
        var office = new XmlDocument();
        var wrapper = Element(office,Dsig,"Wrapper");
        var info = Element(Property(Element(wrapper,Dsig,"SignatureProperties"),"idOfficeV1Details"),Office,"SignatureInfoV1");
        foreach(string field in new[]{"SetupID","SignatureText","SignatureImage","SignatureComments"})
            Element(info,Office,field);
        Element(info,Office,"WindowsVersion",Environment.OSVersion.Version.ToString());
        Element(info,Office,"OfficeVersion","16.0");
        Element(info,Office,"ApplicationVersion","1.0");
        Element(info,Office,"Monitors","1");
        Element(info,Office,"HorizontalResolution","0"); Element(info,Office,"VerticalResolution","0"); Element(info,Office,"ColorDepth","32");
        Element(info,Office,"SignatureProviderId","{00000000-0000-0000-0000-000000000000}");
        Element(info,Office,"SignatureProviderUrl"); Element(info,Office,"SignatureProviderDetails","9");
        Element(info,Office,"SignatureType","1");
        Attach(signature,"idOfficeObject",office);
        using(var key = cert.GetRSAPrivateKey()) {
            Require(key != null,"RSA signing key is unavailable.");
            signature.SigningKey=key;
            signature.ComputeSignature();
        }
        doc.AppendChild(doc.ImportNode(signature.GetXml(),true));
        using(var output=XmlWriter.Create(signaturePath,new XmlWriterSettings { Encoding=new System.Text.UTF8Encoding(false) }))
            doc.Save(output);
    }

    public static void VerifyCompound(string directory,string[] names,string signaturePath,string thumbprint) {
        var doc = new XmlDocument { PreserveWhitespace=true, XmlResolver=null };
        using(var input=XmlReader.Create(signaturePath,new XmlReaderSettings { DtdProcessing=DtdProcessing.Prohibit, MaxCharactersInDocument=16*1024*1024 }))
            doc.Load(input);
        Require(doc.DocumentElement.LocalName=="Signature" && doc.DocumentElement.NamespaceURI==Dsig,"Invalid signature XML.");
        var ns = new XmlNamespaceManager(doc.NameTable);
        ns.AddNamespace("s",Dsig);
        var sig = new SignedXml(doc) { Resolver=null };
        sig.LoadXml(doc.DocumentElement);
        var covered = false;
        foreach (Reference r in sig.SignedInfo.References) {
            Require(r.Uri != null && r.Uri.StartsWith("#",StringComparison.Ordinal),"External signature references are not allowed.");
            foreach(Transform transform in r.TransformChain) {
                var t=transform.Algorithm;
                Require(t==SignedXml.XmlDsigC14NTransformUrl || t==SignedXml.XmlDsigExcC14NTransformUrl ||
                        t==SignedXml.XmlDsigC14NWithCommentsTransformUrl || t==SignedXml.XmlDsigExcC14NWithCommentsTransformUrl,
                        "Unsupported object digest transform.");
            }
            if(r.Uri=="#idPackageObject") covered=true;
        }
        Require(covered,"Signature does not cover the stream manifest.");
        var ids=new HashSet<string>(StringComparer.Ordinal);
        foreach(XmlElement item in doc.SelectNodes("//*[@Id]"))
            Require(ids.Add(item.GetAttribute("Id")), "Duplicate signature object identifier.");
        var pack=doc.DocumentElement.SelectNodes("s:Object[@Id='idPackageObject']/s:Manifest",ns);
        Require(pack.Count == 1,"Missing document stream manifest.");
        bool valid=false;
        foreach(XmlElement encoded in doc.DocumentElement.SelectNodes("s:KeyInfo/s:X509Data/s:X509Certificate",ns)) {
            using(var c=new X509Certificate2(Convert.FromBase64String(encoded.InnerText))) {
                if((String.IsNullOrEmpty(thumbprint)||SameCert(c,thumbprint)) && sig.CheckSignature(c,true)){valid=true;break;}
            }
        }
        Require(valid,"The document signature does not verify with its certificate.");
        var streams=names.Select((name,i)=>new {name, i}).ToDictionary(v=>StreamUri(v.name),v=>Path.Combine(directory,v.i.ToString()),StringComparer.Ordinal);
        foreach(XmlElement r in pack[0].SelectNodes("s:Reference",ns)) {
            string uri=r.GetAttribute("URI");
            string file;
            Require(streams.TryGetValue(uri,out file),"The signed stream is missing or named unexpectedly.");
            var algorithm=r.SelectSingleNode("s:DigestMethod/@Algorithm",ns);
            var value=r.SelectSingleNode("s:DigestValue",ns);
            Require(algorithm!=null && value!=null && !r.SelectNodes("s:Transforms",ns).Cast<XmlNode>().Any(),"Unsupported stream reference.");
            Require(Convert.ToBase64String(Convert.FromBase64String(value.InnerText))==FileDigest(file,algorithm.Value),"A signed stream has changed.");
            streams.Remove(uri);
        }
        Require(streams.Count==0,"The signature does not cover every document stream.");
    }
}
