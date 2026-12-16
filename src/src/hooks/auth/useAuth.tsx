import { useCallback, useEffect, useState } from 'react'

import { signout as signoutAPI, updateLastSeen } from 'src/api/connections'
import { KNLocalStorage } from 'src/utils/KNLocalStorage'
import { getProfileRevision } from 'src/utils/profileScope'

export const PROFILE_KEY = 'KN_PROFILE'

export type Profile = {
  email: string
  profile_image?: string
  name?: string
  /** Provider-declared given name; never derived from display name or email. */
  given_name?: string
  uuid: string
  provider?: string
  sharing_permission?: number
}

export function hasDesktopIdentity(value: unknown): value is Profile {
  if (!value || typeof value !== 'object') return false
  const identity = value as Partial<Profile>
  return typeof identity.email === 'string' && identity.email.trim().length > 0 &&
    typeof identity.uuid === 'string' && identity.uuid.trim().length > 0
}

export interface IAuth {
  fetchProfile: () => void
  profile: Profile | undefined
  updateProfile: (profile?: Profile, expectedProfileRevision?: number) => Promise<void>
  signout: () => void
}

export const useAuth = (): IAuth => {
  const [profile, setProfile] = useState<Profile | undefined>()

  async function downloadAndCreateBlobUrl(imageUrl: string): Promise<string> {
    try {
      const response = await fetch(imageUrl)
      const blob = await response.blob()
      return new Promise((resolve, reject) => {
        const reader = new FileReader()
        reader.onloadend = () => resolve(reader.result as string)
        reader.onerror = reject
        reader.readAsDataURL(blob)
      })
    } catch (error) {
      console.error('Error downloading profile image:', error)
      return imageUrl
    }
  }

  const fetchProfile = useCallback(async () => {
    const storageProfile = await KNLocalStorage.getItem(PROFILE_KEY)
    // Settings can contain a provider marker without a usable identity.
    // Preserve it on disk, but show Sign in rather than a partial account.
    setProfile(hasDesktopIdentity(storageProfile) ? storageProfile : undefined)
  }, [])

  const fetchProfileImg = async (profile?: Profile) => {
    const storageProfile = await KNLocalStorage.getItem(PROFILE_KEY)
    let profileImgOld = undefined
    if (
      storageProfile &&
      typeof storageProfile.profile_image === 'string' &&
      storageProfile.profile_image.includes('data:image')
    ) {
      profileImgOld = storageProfile.profile_image
    }
    if (profile?.profile_image) {
      try {
        const localImageUrl = await downloadAndCreateBlobUrl(profile.profile_image)
        if (!localImageUrl.includes('data:image') && profileImgOld) {
          profile.profile_image = profileImgOld
        } else {
          profile.profile_image = localImageUrl
        }
      } catch (error) {
        console.error('Failed to download and create blob URL for profile image:', error)
      }
    }
    return profile
  }

  const updateProfile = useCallback(async (profile?: Profile, expectedProfileRevision?: number) => {
    if (expectedProfileRevision !== undefined && getProfileRevision() !== expectedProfileRevision) return
    if (profile !== undefined && !hasDesktopIdentity(profile)) {
      throw new Error('Knapsack sign-in returned an incomplete account. Please sign in again.')
    }
    const updatedProfile = await fetchProfileImg(profile ? { ...profile } : profile)
    const committedRevision = await KNLocalStorage.setItemIfCurrent(PROFILE_KEY, updatedProfile, expectedProfileRevision)
    if (committedRevision === null || getProfileRevision() !== committedRevision) return
    if (updatedProfile && import.meta.env.VITE_KNAPSACK_LOCAL_QA_SAFE !== '1') {
      const result = await updateLastSeen(updatedProfile.email)
      if (result.success && result.sharing_permission !== undefined) {
        updatedProfile.sharing_permission = result.sharing_permission
      }
    }

    if (getProfileRevision() === committedRevision) setProfile(updatedProfile)
  }, [])

  const signout = useCallback(() => {
    return signoutAPI()
      .then(() => updateProfile(undefined))
      .catch((error: any) => {
        throw error
      })
  }, [updateProfile])

  useEffect(() => {
    fetchProfile()
  }, [fetchProfile])

  return {
    fetchProfile,
    profile,
    updateProfile,
    signout,
  }
}
