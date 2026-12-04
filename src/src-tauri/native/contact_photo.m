#import <Contacts/Contacts.h>
#import <Foundation/Foundation.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

enum PhotoStatus { PhotoUnavailable = 0, PhotoFound = 1, PhotoPermissionRequired = 2,
                   PhotoDenied = 3, PhotoAmbiguous = 4, PhotoNotFound = 5 };

static NSString *canonicalAddress(NSString *address) {
  if (!address) return nil;
  NSString *clean = [address stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
  if (clean.length == 0 || clean.length > 254 ||
      [clean rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].location != NSNotFound ||
      [clean rangeOfCharacterFromSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].location != NSNotFound)
    return nil;
  NSArray *parts = [clean componentsSeparatedByString:@"@"];
  if (parts.count != 2 || [parts[0] length] == 0 || [parts[1] length] == 0 ||
      [clean rangeOfCharacterFromSet:[NSCharacterSet characterSetWithCharactersInString:@"<>,;"]].location != NSNotFound)
    return nil;
  return [clean lowercaseStringWithLocale:[NSLocale localeWithLocaleIdentifier:@"en_US_POSIX"]];
}

static NSString *photoMime(NSData *data) {
  if (data.length < 8 || data.length > 256 * 1024) return nil;
  const unsigned char *b = data.bytes;
  static const unsigned char png[] = {137,80,78,71,13,10,26,10};
  if (memcmp(b, png, sizeof(png)) == 0) return @"png";
  if (b[0] == 255 && b[1] == 216 && b[2] == 255) return @"jpeg";
  return nil;
}

static NSData *chooseUniquePhoto(NSArray<NSData *> *photos, int *status) {
  NSData *chosen = nil;
  for (NSData *photo in photos) {
    if (!photoMime(photo)) continue;
    if (chosen && ![chosen isEqualToData:photo]) { *status = PhotoAmbiguous; return nil; }
    chosen = photo;
  }
  *status = chosen ? PhotoFound : PhotoNotFound;
  return chosen;
}

// Must be called only on a non-UI worker after an explicit matching-contact action.
// The contextual Rust layer must verify the active Knapsack profile before and after.
int knap_contact_photo_permission(void) {
  if ([NSThread isMainThread]) return PhotoUnavailable;
  @autoreleasepool {
    CNAuthorizationStatus auth = [CNContactStore authorizationStatusForEntityType:CNEntityTypeContacts];
    if (auth == CNAuthorizationStatusAuthorized) return PhotoFound;
    if (auth != CNAuthorizationStatusNotDetermined) return PhotoDenied;
    CNContactStore *store = [CNContactStore new];
    dispatch_semaphore_t wait = dispatch_semaphore_create(0);
    [store requestAccessForEntityType:CNEntityTypeContacts completionHandler:^(BOOL granted, NSError *error) {
      (void)granted; (void)error;
      dispatch_semaphore_signal(wait);
    }];
    if (dispatch_semaphore_wait(wait, dispatch_time(DISPATCH_TIME_NOW, 30LL * NSEC_PER_SEC)) != 0) {
      return PhotoPermissionRequired;
    }
    return [CNContactStore authorizationStatusForEntityType:CNEntityTypeContacts] == CNAuthorizationStatusAuthorized
      ? PhotoFound : PhotoDenied;
  }
}

char *knap_copy_contact_photo(const char *email, int *status) {
  if (!status) return NULL;
  *status = PhotoUnavailable;
  if (!email || [NSThread isMainThread]) return NULL;
  @autoreleasepool {
    NSString *target = canonicalAddress([NSString stringWithUTF8String:email]);
    if (!target) return NULL;
    if ([CNContactStore authorizationStatusForEntityType:CNEntityTypeContacts] != CNAuthorizationStatusAuthorized) {
      *status = PhotoDenied;
      return NULL;
    }
    CNContactStore *store = [CNContactStore new];
    NSPredicate *predicate = [CNContact predicateForContactsMatchingEmailAddress:target];
    NSError *error = nil;
    NSArray<CNContact *> *contacts = [store unifiedContactsMatchingPredicate:predicate
      keysToFetch:@[CNContactEmailAddressesKey, CNContactThumbnailImageDataKey] error:&error];
    if (error || !contacts) return NULL;

    NSMutableArray<NSData *> *photos = [NSMutableArray array];
    for (CNContact *contact in contacts) {
      bool exact = false;
      for (CNLabeledValue<NSString *> *entry in contact.emailAddresses) {
        if ([canonicalAddress(entry.value) isEqualToString:target]) { exact = true; break; }
      }
      if (exact && photoMime(contact.thumbnailImageData)) [photos addObject:contact.thumbnailImageData];
    }
    NSData *chosen = chooseUniquePhoto(photos, status);
    if (!chosen) return NULL;
    NSString *result = [NSString stringWithFormat:@"data:image/%@;base64,%@", photoMime(chosen),
       [chosen base64EncodedStringWithOptions:0]];
    return strdup(result.UTF8String);
  }

}

void knap_free_contact_photo(char *p) { free(p); }

#ifdef KNAP_SYNTHETIC_PHOTO_TEST
#include <assert.h>
int main(void) {
  @autoreleasepool {
    assert([canonicalAddress(@" Person@Example.Invalid ") isEqualToString:@"person@example.invalid"]);
    assert(canonicalAddress(@"person@example.invalid\nnext") == nil);
    assert(canonicalAddress(@"a@example.invalid,other@example.invalid") == nil);
    NSData *one = [NSData dataWithBytes:"\xff\xd8\xff\x01\x00\x01\x00\x00" length:8];
    NSData *two = [NSData dataWithBytes:"\xff\xd8\xff\x02\x00\x01\x00\x00" length:8];
    NSData *bad = [@"<svg xmlns='fake'>" dataUsingEncoding:NSUTF8StringEncoding];
    int status = PhotoUnavailable;
    assert(chooseUniquePhoto(@[one, one, bad], &status) == one && status == PhotoFound);
    assert(chooseUniquePhoto(@[one, two], &status) == nil && status == PhotoAmbiguous);
    assert(chooseUniquePhoto(@[bad], &status) == nil && status == PhotoNotFound);
    assert(photoMime([NSData data]) == nil);
  }
  return 0;
}
#endif
